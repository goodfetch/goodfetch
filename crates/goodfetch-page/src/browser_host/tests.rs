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
use super::remote_sessions::{InternedLend, RemoteState};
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

        // Once gen 2 has attached (`next_generation == 2`), gen 1's real
        // `on_link_lost_if` predicate rejects the stale loss under the tracker
        // lock, leaving tracker `Open` with no pause.
        let (_peer2, link2) = in_memory_pair().await;
        link.attach_connection(link2, Arc::clone(&remote));
        let _ = link.tracker.on_host_back(true).await;
        assert_eq!(
            link.tracker
                .on_link_lost_if(|| {
                    !link.shutdown.is_cancelled() && !link.calls.lock().has_newer_generation(gen1)
                })
                .await
                .expect("superseded gen-1 on_link_lost_if succeeds as no-op"),
            None,
            "superseded gen-1 on_link_lost_if must not transition tracker to Offline"
        );
        assert_eq!(
            link.tracker.state().await,
            SessionState::Open,
            "superseded on_transport_lost must leave tracker Open"
        );
        assert_eq!(
            link.tracker.pause_reason().await,
            None,
            "superseded on_transport_lost must not leave an offline Human pause"
        );

        // A superseded `apply_offline_effect(gen1)` after gen 2 attached must
        // skip raising a stale offline pause and never prematurely call
        // `on_host_back(true)`.
        link.apply_offline_effect(gen1).await;
        assert!(!run.progress.is_paused());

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
        TransportGeneration(1),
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
        let (remote, link, _outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 8);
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
        let (remote, link, _outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 8);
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
        let (remote, link, _outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 8);
        let opened = lend_result(&remote, &link, json!({"cdp_endpoint_id": "lend-7"}));
        let key = RouteKey::extract(&opened).expect("a lending handle");
        remote.record_forwarded_result(
            &CDP_ENDPOINT_CLOSE,
            &key,
            &link,
            TransportGeneration(1),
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

#[derive(Debug)]
struct ScriptedAttachLease {
    check_result: Result<(), goodfetch_engine::lease::LeaseEnded>,
    work_item_id: String,
    signal: tokio::sync::watch::Receiver<goodfetch_engine::lease::AttachLeaseSignal>,
    commit_err: Option<String>,
    dropped_flag: Option<Arc<crate::sync::AtomicBool>>,
}

struct DropFlag(Arc<crate::sync::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, crate::sync::Ordering::SeqCst);
    }
}

impl goodfetch_engine::lease::LeaseCheck for ScriptedAttachLease {
    fn check(&self) -> Result<(), goodfetch_engine::lease::LeaseEnded> {
        self.check_result
    }

    fn withheld(
        &self,
        ended: goodfetch_engine::lease::LeaseEnded,
        method: &str,
    ) -> goodfetch_engine::CallError {
        goodfetch_engine::CallError::new(
            &goodfetch_protocol::page::lend::ATTACH_ENDED,
            format!("{method} withheld: {ended:?}"),
            &json!({}),
        )
    }

    fn attach_ended(
        &self,
        ended: goodfetch_engine::lease::LeaseEnded,
    ) -> Option<goodfetch_engine::CallError> {
        let details = goodfetch_protocol::page::lend::AttachEndedDetails {
            reason: ended.as_attach_reason(),
            work_item_id: Some(self.work_item_id.clone()),
        };
        Some(goodfetch_engine::CallError::new(
            &goodfetch_protocol::page::lend::ATTACH_ENDED,
            "Work item lease ended before attach completed.",
            &details,
        ))
    }

    fn reserve_session_for_attach(
        &self,
        _session_id: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Option<goodfetch_engine::lease::AttachReservation>,
                        goodfetch_engine::CallError,
                    >,
                > + Send
                + '_,
        >,
    > {
        let signal = self.signal.clone();
        let work_item_id = self.work_item_id.clone();
        let commit_err = self.commit_err.clone();
        let dropped_flag = self.dropped_flag.clone();
        Box::pin(async move {
            let commit = commit_err.map(|msg| {
                Box::pin(async move {
                    Err(goodfetch_engine::run_state::RunStateError::Sqlite {
                        path: std::path::PathBuf::from("test-run.sqlite"),
                        message: msg,
                    })
                }) as goodfetch_engine::lease::LendCommitFuture
            });
            let guard: Box<dyn Send + Sync> = match dropped_flag {
                Some(flag) => Box::new(DropFlag(flag)),
                None => Box::new(()),
            };
            Ok(Some(
                goodfetch_engine::lease::AttachReservation::with_commit(
                    work_item_id,
                    signal,
                    commit,
                    guard,
                ),
            ))
        })
    }
}

fn parse_attach_lease_outbound(outbound: Outbound) -> goodfetch_engine::lease::AttachLeaseNotice {
    let bytes = match outbound {
        Outbound::Bytes(bytes) | Outbound::Request { bytes, .. } => bytes,
    };
    let msg: Value = serde_json::from_slice(&bytes).expect("valid wire json");
    assert_eq!(
        msg["method"],
        json!(goodfetch_engine::lease::ATTACH_LEASE_NOTIFICATION)
    );
    serde_json::from_value(msg["params"].clone()).expect("valid AttachLeaseNotice")
}

#[test]
fn early_attach_cut_reconciles_when_register_remote_lend_completes() {
    use crate::sync::{AtomicBool, Ordering};
    use goodfetch_engine::lease::{AttachCutNotice, AttachLeaseSignal, AttachReservation};
    use goodfetch_protocol::audit::{LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};
    use goodfetch_protocol::page::lend::AttachCutReason;

    run_with_context(|run, context| async move {
        let (_remote, link, _tx, _rx) = test_link_with_channel(&run, &context, 8);
        let (_tx, rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let dropped = Arc::new(AtomicBool::new(false));
        let reservation = AttachReservation::with_commit(
            "wi-early-cut".to_owned(),
            rx.clone(),
            None,
            DropFlag(Arc::clone(&dropped)),
        );

        // `$/attach_cut` arrives BEFORE `register_remote_lend` finishes.
        link.handle_attach_cut(
            TransportGeneration(1),
            "remote-eid-early".to_owned(),
            None,
            AttachCutNotice {
                cdp_endpoint_id: "remote-eid-early".to_owned(),
                page_id: "remote-page-early".to_owned(),
                session_id: "remote-session-early".to_owned(),
                reason: AttachCutReason::LeaseLost,
                work_item_id: Some("wi-early-cut".to_owned()),
            },
        )
        .await;
        assert!(
            link.lends
                .lock()
                .early_cuts
                .contains_key("remote-eid-early"),
            "early $/attach_cut must be buffered until register_remote_lend runs"
        );

        assert!(
            !link
                .register_remote_lend(
                    "bh-cdp-endpoint-early".to_owned(),
                    "remote-eid-early".to_owned(),
                    "bh-page-early".to_owned(),
                    Some(reservation),
                    Some(rx),
                    TransportGeneration(1),
                )
                .await
        );

        assert!(
            !link.lends.lock().open.contains_key("bh-cdp-endpoint-early"),
            "reconciled early cut must not stay in link.lends.open"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "reconciled early cut must release AttachReservation immediately"
        );

        let row: (Option<String>, Option<String>) = link
            .run_state
            .read(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT cut_reason, cut_at FROM raw_cdp_attaches WHERE attach_id = ?1",
                )?;
                stmt.query_row(["bh-cdp-endpoint-early"], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
            })
            .await
            .expect("read raw_cdp_attaches row");
        assert_eq!(row.0.as_deref(), Some("lease_lost"));
        assert!(row.1.is_some(), "cut_at must be populated");

        let entries = link.audit.entries_after(0).expect("read audit entries");
        assert!(
            entries.iter().any(|e| e.kind == LENT_PAGE_ATTACHED.name
                && e.details["cdp_endpoint_id"] == json!("bh-cdp-endpoint-early")),
            "audit must record lent_page_attached"
        );
        assert!(
            entries.iter().any(|e| e.kind == LENT_PAGE_ENDED.name
                && e.details["cdp_endpoint_id"] == json!("bh-cdp-endpoint-early")
                && e.details["reason"] == json!("lease_lost")
                && e.details["work_item_id"] == json!("wi-early-cut")),
            "audit must record lent_page_ended with lease_lost"
        );

        link.shutdown().await;
    });
}

#[test]
fn reserve_remote_lend_fails_fast_with_attach_ended_when_lease_already_ended() {
    use goodfetch_engine::lease::{AttachLeaseSignal, LeaseEnded};
    use goodfetch_protocol::page::lend::{ATTACH_ENDED, AttachEndReason};

    run_with_context(|run, context| async move {
        let (remote, link, _outgoing, mut outgoing_rx) = test_link_with_channel(&run, &context, 8);
        let expired_pid = PageId("bh-page-expired".to_owned());
        let signal_ended_pid = PageId("bh-page-signal-ended".to_owned());

        let (_tx1, rx1) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(10),
        });
        let expired_lease = Arc::new(ScriptedAttachLease {
            check_result: Err(LeaseEnded::Lost),
            work_item_id: "wi-expired".to_owned(),
            signal: rx1,
            commit_err: None,
            dropped_flag: None,
        });

        let (_tx2, rx2) =
            tokio::sync::watch::channel(AttachLeaseSignal::Ended(AttachEndReason::LeaseReleased));
        let signal_ended_lease = Arc::new(ScriptedAttachLease {
            check_result: Ok(()),
            work_item_id: "wi-signal-released".to_owned(),
            signal: rx2,
            commit_err: None,
            dropped_flag: None,
        });

        {
            let mut state = remote.lock_state();
            state.pages.insert(
                expired_pid.clone(),
                (Arc::clone(&link), PageId("remote-expired".to_owned())),
            );
            state.page_leases.insert(expired_pid.clone(), expired_lease);
            state.pages.insert(
                signal_ended_pid.clone(),
                (Arc::clone(&link), PageId("remote-signal-ended".to_owned())),
            );
            state
                .page_leases
                .insert(signal_ended_pid.clone(), signal_ended_lease);
        }

        let err1 = remote
            .reserve_remote_lend(&link, &expired_pid, &context)
            .await
            .err()
            .expect("expired check() must fail fast with attach_ended");
        assert_eq!(err1.code(), ATTACH_ENDED.name);
        assert_eq!(
            err1.details().and_then(|d| d.get("reason")),
            Some(&json!("lease_lost"))
        );
        assert_eq!(
            err1.details().and_then(|d| d.get("work_item_id")),
            Some(&json!("wi-expired"))
        );

        let err2 = remote
            .reserve_remote_lend(&link, &signal_ended_pid, &context)
            .await
            .err()
            .expect("Ended signal must fail fast with attach_ended");
        assert_eq!(err2.code(), ATTACH_ENDED.name);
        assert_eq!(
            err2.details().and_then(|d| d.get("reason")),
            Some(&json!("lease_released"))
        );
        assert_eq!(
            err2.details().and_then(|d| d.get("work_item_id")),
            Some(&json!("wi-signal-released"))
        );

        assert!(
            matches!(
                outgoing_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "failed reserve_remote_lend must send zero $/attach_lease Grants"
        );
        link.shutdown().await;
    });
}

#[test]
fn attach_lease_forwarder_delivers_mid_rtt_renewal_and_pre_spawn_ended_cut() {
    use goodfetch_engine::lease::{AttachLeaseNotice, AttachLeaseSignal, AttachReservation};
    use goodfetch_protocol::page::lend::AttachEndReason;

    run_with_context(|run, context| async move {
        let (_remote, link, _outgoing, mut outgoing_rx) =
            test_link_with_channel(&run, &context, 16);

        // Case 1: Renewal sent between `Grant` (`borrow_and_update`) and
        // `register_remote_lend` must be forwarded immediately, followed by Cut.
        let (tx1, rx1) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let mut pinned_rx1 = rx1.clone();
        let _ = *pinned_rx1.borrow_and_update();
        tx1.send(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(45),
        })
        .expect("send mid-RTT renewal");
        let res1 = AttachReservation::with_commit("wi-renew".to_owned(), rx1, None, ());

        assert!(
            link.register_remote_lend(
                "bh-cdp-renew".to_owned(),
                "remote-cdp-renew".to_owned(),
                "bh-page-renew".to_owned(),
                Some(res1),
                Some(pinned_rx1),
                TransportGeneration(1),
            )
            .await
        );

        let renew_notice = parse_attach_lease_outbound(
            tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                .await
                .expect("mid-RTT renewal must arrive")
                .expect("outbound frame"),
        );
        assert_eq!(
            renew_notice,
            AttachLeaseNotice::Renew {
                cdp_endpoint_id: "remote-cdp-renew".to_owned(),
                remaining_ms: 45_000,
            }
        );

        tx1.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseLost))
            .expect("send lease lost");
        let cut_notice1 = parse_attach_lease_outbound(
            tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                .await
                .expect("lease lost cut must arrive")
                .expect("outbound frame"),
        );
        assert_eq!(
            cut_notice1,
            AttachLeaseNotice::Cut {
                cdp_endpoint_id: "remote-cdp-renew".to_owned(),
                end_reason: AttachEndReason::LeaseLost,
            }
        );

        // Case 2: Lease ends and drops `tx2` BEFORE `register_remote_lend` spawns
        // the forwarder; forwarder must still inspect `*rx.borrow()` and emit Cut.
        let (tx2, rx2) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let mut pinned_rx2 = rx2.clone();
        let _ = *pinned_rx2.borrow_and_update();
        tx2.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseReleased))
            .expect("send pre-spawn release");
        drop(tx2);
        let res2 = AttachReservation::with_commit("wi-ended-pre".to_owned(), rx2, None, ());

        assert!(
            link.register_remote_lend(
                "bh-cdp-ended-pre".to_owned(),
                "remote-cdp-ended-pre".to_owned(),
                "bh-page-ended-pre".to_owned(),
                Some(res2),
                Some(pinned_rx2),
                TransportGeneration(1),
            )
            .await
        );

        let cut_notice2 = parse_attach_lease_outbound(
            tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                .await
                .expect("pre-spawn ended cut must arrive even after sender drop")
                .expect("outbound frame"),
        );
        assert_eq!(
            cut_notice2,
            AttachLeaseNotice::Cut {
                cdp_endpoint_id: "remote-cdp-ended-pre".to_owned(),
                end_reason: AttachEndReason::LeaseReleased,
            }
        );

        link.shutdown().await;
    });
}

#[test]
fn remote_page_lend_cancel_and_error_revoke_pending_grant() {
    use goodfetch_engine::lease::{AttachLeaseNotice, AttachLeaseSignal};
    use goodfetch_protocol::page::lend::SESSION_RESERVED;

    // 1) Error reply from remote Browser host revokes its pending grant.
    run_with_context(|run, context| async move {
        let (remote, link, _outgoing, mut outgoing_rx) = test_link_with_channel(&run, &context, 16);
        let pid = PageId("bh-page-revoke-err".to_owned());
        let (_tx, rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let lease = Arc::new(ScriptedAttachLease {
            check_result: Ok(()),
            work_item_id: "wi-revoke-err".to_owned(),
            signal: rx,
            commit_err: None,
            dropped_flag: None,
        });
        {
            let mut state = remote.lock_state();
            state.pages.insert(
                pid.clone(),
                (Arc::clone(&link), PageId("remote-page-revoke".to_owned())),
            );
            state.page_leases.insert(pid.clone(), lease);
        }

        let (forward_res, ()) = tokio::join!(
            Arc::clone(&remote).deferred_forward(
                &PAGE_LEND,
                RouteKey::Page(pid.clone()),
                Arc::clone(&link),
                json!({ "page_id": "remote-page-revoke" }),
                None,
                false,
                false,
                None,
                context.clone(),
            ),
            async {
                // First outbound frame is Grant; second is the page.lend request.
                let first = tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                    .await
                    .expect("grant outbound")
                    .expect("grant frame");
                let grant = parse_attach_lease_outbound(first);
                let grant_id = match grant {
                    AttachLeaseNotice::Grant {
                        ref page_id,
                        grant_id,
                        ..
                    } => {
                        assert_eq!(page_id, "remote-page-revoke");
                        grant_id.expect("grant_id must be set")
                    }
                    other => panic!("expected Grant, got {other:?}"),
                };

                let req_frame = tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                    .await
                    .expect("page.lend outbound")
                    .expect("page.lend frame");
                let req_id = match req_frame {
                    Outbound::Request { id, .. } => id,
                    Outbound::Bytes(_) => panic!("expected Outbound::Request for page.lend"),
                };
                // Simulate Browser host refusing page.lend with session_reserved.
                let pending = link
                    .calls
                    .lock()
                    .pending
                    .remove(&req_id)
                    .expect("pending page.lend");
                let _ = pending.reply.send(Err(goodfetch_engine::CallError::new(
                    &SESSION_RESERVED,
                    "Session reserved",
                    &json!({}),
                )
                .to_error_object()));

                // RevokeGrant with matching grant_id must follow.
                let revoke_frame = tokio::time::timeout(Duration::from_secs(2), outgoing_rx.recv())
                    .await
                    .expect("RevokeGrant outbound")
                    .expect("RevokeGrant frame");
                let revoke = parse_attach_lease_outbound(revoke_frame);
                assert_eq!(
                    revoke,
                    AttachLeaseNotice::RevokeGrant {
                        page_id: "remote-page-revoke".to_owned(),
                        grant_id: Some(grant_id),
                    }
                );
            }
        );

        let err = forward_res.expect_err("remote session_reserved must propagate");
        assert_eq!(err.code(), SESSION_RESERVED.name);
        link.shutdown().await;
    });

    // 2) Cancel after Grant before enqueue_call sends RevokeGrant and returns call_cancelled.
    run_with_cancellable_context(false, |run, context, trigger_cancel, _resume| async move {
        let (remote, link, _outgoing, mut outgoing_rx) = test_link_with_channel(&run, &context, 16);
        let pid = PageId("bh-page-revoke-cancel".to_owned());
        let (_tx, rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let lease = Arc::new(ScriptedAttachLease {
            check_result: Ok(()),
            work_item_id: "wi-revoke-cancel".to_owned(),
            signal: rx,
            commit_err: None,
            dropped_flag: None,
        });
        {
            let mut state = remote.lock_state();
            state.pages.insert(
                pid.clone(),
                (Arc::clone(&link), PageId("remote-page-cancel".to_owned())),
            );
            state.page_leases.insert(pid.clone(), lease);
        }

        let reserved = remote
            .reserve_remote_lend(&link, &pid, &context)
            .await
            .expect("reserve_remote_lend")
            .expect("reserved");
        let grant_id =
            match parse_attach_lease_outbound(outgoing_rx.try_recv().expect("Grant sent")) {
                AttachLeaseNotice::Grant { grant_id, .. } => grant_id.expect("grant_id"),
                other => panic!("expected Grant, got {other:?}"),
            };

        trigger_cancel.notify_one();
        while !context.is_cancelled() {
            tokio::task::yield_now().await;
        }
        let enqueued = link
            .enqueue_call(
                PAGE_LEND.name,
                json!({ "page_id": "remote-page-cancel" }),
                true,
                None,
                false,
            )
            .expect("enqueue");
        let err = Arc::clone(&remote)
            .finish_forwarded(
                &PAGE_LEND,
                RouteKey::Page(pid),
                Arc::clone(&link),
                enqueued,
                false,
                false,
                None,
                None,
                Some("bh-page-revoke-cancel".to_owned()),
                Some(reserved.reservation),
                Some(reserved.signal_rx),
                Some(reserved.pending_grant),
                context.clone(),
            )
            .await
            .expect_err("cancelled remote page.lend must error");
        assert_eq!(err.code(), CALL_CANCELLED.name);

        let mut saw_revoke = false;
        while let Ok(frame) = outgoing_rx.try_recv() {
            let bytes = match frame {
                Outbound::Bytes(b) | Outbound::Request { bytes: b, .. } => b,
            };
            let msg: Value = serde_json::from_slice(&bytes).expect("json");
            if msg["method"] == json!(goodfetch_engine::lease::ATTACH_LEASE_NOTIFICATION) {
                let notice: AttachLeaseNotice =
                    serde_json::from_value(msg["params"].clone()).expect("notice");
                if notice
                    == (AttachLeaseNotice::RevokeGrant {
                        page_id: "remote-page-cancel".to_owned(),
                        grant_id: Some(grant_id),
                    })
                {
                    saw_revoke = true;
                }
            }
        }
        assert!(
            saw_revoke,
            "cancelled remote page.lend must send matching RevokeGrant"
        );
        link.shutdown().await;
    });
}

#[test]
fn finish_forwarded_removes_state_lends_entry_when_attach_commit_fails() {
    use goodfetch_engine::lease::AttachLeaseSignal;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;

    run_with_context(|run, context| async move {
        let (remote, link, peer_conn) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let (peer_reader, mut peer_writer) = peer_conn.split();
        let mut peer_lines = BufReader::new(peer_reader).lines();

        let pid = PageId("bh-page-commit-fail".to_owned());
        let (_tx, rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let lease = Arc::new(ScriptedAttachLease {
            check_result: Ok(()),
            work_item_id: "wi-commit-fail".to_owned(),
            signal: rx,
            commit_err: Some("simulated sqlite busy".to_owned()),
            dropped_flag: None,
        });
        {
            let mut state = remote.lock_state();
            state.pages.insert(
                pid.clone(),
                (
                    Arc::clone(&link),
                    PageId("remote-page-commit-fail".to_owned()),
                ),
            );
            state.page_leases.insert(pid.clone(), lease);
        }

        let (forward_res, closed_remote_eid) = tokio::join!(
            Arc::clone(&remote).deferred_forward(
                &PAGE_LEND,
                RouteKey::Page(pid.clone()),
                Arc::clone(&link),
                json!({ "page_id": "remote-page-commit-fail" }),
                None,
                false,
                false,
                None,
                context.clone(),
            ),
            async {
                let mut closed_eid = None;
                while let Some(line) =
                    tokio::time::timeout(Duration::from_secs(2), peer_lines.next_line())
                        .await
                        .expect("peer read timeout")
                        .expect("peer read io")
                {
                    let msg: Value = serde_json::from_str(&line).expect("peer json");
                    if msg["method"] == json!(PAGE_LEND.name) {
                        let mut reply = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {
                                "cdp_endpoint_id": "remote-lend-commit-fail",
                                "url": "ws://127.0.0.1:9222/devtools/browser/remote-lend-commit-fail",
                                "headers": {},
                            }
                        }))
                        .expect("encode lend reply");
                        reply.push(b'\n');
                        peer_writer.write_all(&reply).await.expect("write reply");
                        peer_writer.flush().await.expect("flush reply");
                    } else if msg["method"] == json!(CDP_ENDPOINT_CLOSE.name) {
                        closed_eid = msg["params"]["cdp_endpoint_id"].as_str().map(str::to_owned);
                        let mut reply = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {}
                        }))
                        .expect("encode close reply");
                        reply.push(b'\n');
                        peer_writer
                            .write_all(&reply)
                            .await
                            .expect("write close reply");
                        peer_writer.flush().await.expect("flush close reply");
                        break;
                    }
                }
                closed_eid
            }
        );

        let err = forward_res.expect_err("commit failure must return RUN_STATE_UNAVAILABLE");
        assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
        assert_eq!(
            closed_remote_eid.as_deref(),
            Some("remote-lend-commit-fail"),
            "commit failure must close remote lending endpoint"
        );
        assert!(
            remote.lock_state().lends.is_empty(),
            "commit failure must remove interned local_eid from state.lends"
        );
        assert!(
            link.lends.lock().open.is_empty(),
            "commit failure must not register open remote lend"
        );
        link.shutdown().await;
    });
}

/// Regression for disp-B5: when `on_transport_lost(gen)` fires before or during
/// `finish_page_lend` / `register_remote_lend`, the lend pinned to `gen` drops
/// its `AttachReservation`, records `raw_cdp_attaches.cut_reason = "unconfirmed"`
/// and `lent_page_ended`, prunes `RemoteState::lends`, and never clobbers the
/// offline `tracker` back to `SessionState::Lent`.
///
/// Covers: `story:3-44`, `story:3-45`
#[test]
fn transport_lost_before_finish_page_lend_drops_reservation_records_unconfirmed_and_preserves_offline_tracker()
 {
    use crate::sync::{AtomicBool, Ordering};
    use goodfetch_engine::lease::{AttachLeaseSignal, AttachReservation};
    use goodfetch_protocol::audit::{LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};

    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Personal, &run, &context);
        let (outgoing, _outgoing_rx) = mpsc::channel::<Outbound>(8);
        let (generation, _) = link
            .calls
            .lock()
            .attach_transport(outgoing, link.shutdown.child_token());
        link.tracker.set_lifecycle(SessionState::Open).await;

        let local_eid = "bh-cdp-lost-race".to_owned();
        let remote_eid = "remote-cdp-lost-race".to_owned();
        remote.lock_state().lends.insert(
            local_eid.clone(),
            (Arc::clone(&link), generation, remote_eid.clone()),
        );

        let (_tx, rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let dropped = Arc::new(AtomicBool::new(false));
        let reservation = AttachReservation::with_commit(
            "wi-lost-race".to_owned(),
            rx.clone(),
            None,
            DropFlag(Arc::clone(&dropped)),
        );

        // Transport is lost BEFORE `finish_page_lend` runs (e.g., while
        // `page.lend` reply was processed and commit/registration raced EOF).
        link.on_transport_lost(generation, &remote).await;
        assert!(
            matches!(link.tracker.state().await, SessionState::Offline(_)),
            "personal Browser host tracker must transition to Offline on link loss"
        );

        // Now `finish_page_lend` executes for the stale generation.
        remote
            .finish_page_lend(
                &link,
                generation,
                Some(InternedLend {
                    local_eid: local_eid.clone(),
                    remote_eid: remote_eid.clone(),
                    mapped: true,
                }),
                Some("bh-page-lost-race".to_owned()),
                Some(reservation),
                Some(rx),
            )
            .await
            .expect("finish_page_lend reconciles lost generation cleanly");

        assert!(
            dropped.load(Ordering::SeqCst),
            "lost generation must drop AttachReservation immediately"
        );
        assert!(
            !link.lends.lock().open.contains_key(&local_eid),
            "lost generation must not leave lend open in link.lends"
        );
        assert!(
            !remote.lock_state().lends.contains_key(&local_eid),
            "lost generation must prune RemoteState::lends"
        );
        assert!(
            matches!(link.tracker.state().await, SessionState::Offline(_)),
            "finish_page_lend on lost generation must never clobber Offline tracker back to Lent"
        );

        let row: (Option<String>, Option<String>) = link
            .run_state
            .read(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT cut_reason, cut_at FROM raw_cdp_attaches WHERE attach_id = ?1",
                )?;
                stmt.query_row(["bh-cdp-lost-race"], |row| Ok((row.get(0)?, row.get(1)?)))
            })
            .await
            .expect("read raw_cdp_attaches row");
        assert_eq!(row.0.as_deref(), Some("unconfirmed"));
        assert!(row.1.is_some(), "cut_at must be recorded");

        let entries = link.audit.entries_after(0).expect("read audit entries");
        assert!(
            entries.iter().any(|e| e.kind == LENT_PAGE_ATTACHED.name
                && e.details["cdp_endpoint_id"] == json!("bh-cdp-lost-race")),
            "audit must record lent_page_attached"
        );
        assert!(
            entries.iter().any(|e| e.kind == LENT_PAGE_ENDED.name
                && e.details["cdp_endpoint_id"] == json!("bh-cdp-lost-race")
                && e.details["reason"] == json!("unconfirmed")
                && e.details["work_item_id"] == json!("wi-lost-race")),
            "audit must record lent_page_ended with unconfirmed"
        );

        link.shutdown().await;
    });
}

/// Regression for R3 B4: when a Personal Browser host reconnects
/// (`handle_personal_reconnect` -> `attach_connection`) before `LinkReader(N)`
/// runs `on_transport_lost(N)` (whether generation `N` is still attached or
/// already detached by `LinkReader` right before `on_transport_lost`), open
/// generation-`N` lends are retired atomically under `calls -> lends`: their
/// `AttachReservation` drops, `raw_cdp_attaches.cut_reason = "unconfirmed"` and
/// `LENT_PAGE_ENDED` are recorded, `link.lends.open` and `remote.state.lends`
/// are emptied, `tracker` returns to `SessionState::Open`, and gen-`N`'s lease
/// forwarder never sends `$/attach_lease` over gen-`N + 1`'s transport.
///
/// Covers: `story:3-44`, `story:3-45`, `story:5-111`
#[test]
fn personal_reconnect_before_on_transport_lost_retires_stale_gen_lends() {
    use crate::sync::{AtomicBool, Ordering};
    use goodfetch_engine::lease::{
        ATTACH_LEASE_NOTIFICATION, AttachLeaseSignal, AttachReservation,
    };
    use goodfetch_protocol::audit::LENT_PAGE_ENDED;
    use goodfetch_protocol::catalog::PROTOCOL_VERSION;

    use super::negotiation::NegotiatedProtocol;
    use super::personal::AcceptedPersonalHost;

    run_with_context(|run, context| async move {
        // --- Subcase 1: `handle_personal_reconnect` runs while gen 1 is still
        // attached (before `LinkReader(1)` enters `on_transport_lost(1)`). ---
        let (remote, link, _peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        link.tracker.set_lifecycle(SessionState::Lent).await;

        let local_eid = "bh-cdp-reconnect-race".to_owned();
        let remote_eid = "remote-cdp-reconnect-race".to_owned();
        remote.lock_state().lends.insert(
            local_eid.clone(),
            (Arc::clone(&link), gen1, remote_eid.clone()),
        );

        let (lease_tx, lease_rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let dropped = Arc::new(AtomicBool::new(false));
        let reservation = AttachReservation::with_commit(
            "wi-reconnect-race".to_owned(),
            lease_rx.clone(),
            None,
            DropFlag(Arc::clone(&dropped)),
        );
        assert!(
            link.register_remote_lend(
                local_eid.clone(),
                remote_eid.clone(),
                "bh-page-reconnect-race".to_owned(),
                Some(reservation),
                Some(lease_rx),
                gen1,
            )
            .await,
            "gen-1 lend must register while gen 1 is active"
        );
        assert!(link.lends.lock().open.contains_key(&local_eid));

        // Spawn a mock gen-2 peer that replies OK to `run.start` and records
        // any unexpected `$/attach_lease` notifications received on gen 2.
        let (peer2, link2) = in_memory_pair().await;
        let saw_stale_lease = Arc::new(AtomicBool::new(false));
        let saw_stale_lease_bg = Arc::clone(&saw_stale_lease);
        let peer2_tasks = tokio_util::task::TaskTracker::new();
        peer2_tasks.spawn(async move {
            let (reader, mut writer) = peer2.split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let parsed: Value = serde_json::from_str(&line).expect("jsonrpc line");
                let method = parsed.get("method").and_then(Value::as_str);
                if method == Some(ATTACH_LEASE_NOTIFICATION) {
                    saw_stale_lease_bg.store(true, Ordering::SeqCst);
                }
                if method == Some(RUN_START.name) {
                    let id = parsed.get("id").cloned().expect("run.start id");
                    let reply = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n");
                    writer.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });
        peer2_tasks.close();

        let negotiated =
            NegotiatedProtocol::settle(PROTOCOL_VERSION, PROTOCOL_VERSION).expect("same minor");
        link.handle_personal_reconnect(
            AcceptedPersonalHost {
                connection: link2,
                negotiated,
            },
            Arc::clone(&remote),
        )
        .await;

        assert!(
            dropped.load(Ordering::SeqCst),
            "Personal reconnect must drop gen-1 AttachReservation"
        );
        assert!(
            link.lends.lock().open.is_empty(),
            "Personal reconnect must clear gen-1 lends from link.lends.open"
        );
        assert!(
            remote.lock_state().lends.is_empty(),
            "Personal reconnect must prune gen-1 lends from remote.state.lends"
        );
        assert_eq!(
            link.tracker.state().await,
            SessionState::Open,
            "Personal reconnect retiring gen-1 lends must leave tracker Open, not stuck Lent"
        );

        let row: (Option<String>, Option<String>) = link
            .run_state
            .read(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT cut_reason, cut_at FROM raw_cdp_attaches WHERE attach_id = ?1",
                )?;
                stmt.query_row(["bh-cdp-reconnect-race"], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
            })
            .await
            .expect("read raw_cdp_attaches row");
        assert_eq!(row.0.as_deref(), Some("unconfirmed"));
        assert!(row.1.is_some(), "cut_at must be recorded");

        // Firing a renewal on gen 1's lease channel after reconnect must NOT
        // send any `$/attach_lease` frame over gen 2's transport.
        let _ = lease_tx.send(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(15),
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !saw_stale_lease.load(Ordering::SeqCst),
            "retired gen-1 lease forwarder must never write $/attach_lease onto gen 2"
        );

        // Late `on_transport_lost(gen1)` after reconnect must be a clean no-op
        // (no duplicate `lent_page_ended`, tracker stays `Open`).
        link.on_transport_lost(gen1, &remote).await;
        assert_eq!(link.tracker.state().await, SessionState::Open);
        let ended_count = link
            .audit
            .entries_after(0)
            .expect("read audit entries")
            .into_iter()
            .filter(|e| {
                e.kind == LENT_PAGE_ENDED.name
                    && e.details["cdp_endpoint_id"] == json!("bh-cdp-reconnect-race")
                    && e.details["reason"] == json!("unconfirmed")
                    && e.details["work_item_id"] == json!("wi-reconnect-race")
            })
            .count();
        assert_eq!(
            ended_count, 1,
            "LENT_PAGE_ENDED must be audited exactly once for the retired gen-1 lend"
        );

        link.shutdown().await;
        peer2_tasks.wait().await;

        // --- Subcase 2: `LinkReader(1)` already detached gen-1 transport
        // (`calls.transport == None`), then gen-2 `attach_connection` runs
        // before `on_transport_lost(1)`. ---
        let (remote2, link_b, _peer_b1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let local_eid_2 = "bh-cdp-detached-reconnect-race".to_owned();
        let remote_eid_2 = "remote-cdp-detached-reconnect-race".to_owned();
        remote2.lock_state().lends.insert(
            local_eid_2.clone(),
            (Arc::clone(&link_b), gen1, remote_eid_2.clone()),
        );
        let (_tx2, rx2) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let dropped_2 = Arc::new(AtomicBool::new(false));
        let reservation_2 = AttachReservation::with_commit(
            "wi-detached-race".to_owned(),
            rx2.clone(),
            None,
            DropFlag(Arc::clone(&dropped_2)),
        );
        assert!(
            link_b
                .register_remote_lend(
                    local_eid_2.clone(),
                    remote_eid_2.clone(),
                    "bh-page-detached-race".to_owned(),
                    Some(reservation_2),
                    Some(rx2),
                    gen1,
                )
                .await
        );
        // Simulate `LinkReader(1)` detaching gen 1 before calling `on_transport_lost(1)`.
        let detached = link_b.calls.lock().detach_generation(gen1);
        assert!(detached.is_some());
        if let Some(prev) = detached {
            prev.transport_shutdown.cancel();
        }
        let (_peer_b2, link_b2) = in_memory_pair().await;
        let dropped_lends = link_b.attach_connection(link_b2, Arc::clone(&remote2));
        assert_eq!(
            dropped_lends.len(),
            1,
            "attach_connection must retire gen-1 lends even when LinkReader already detached gen 1"
        );
        link_b.retire_dropped_lends(dropped_lends).await;
        assert!(dropped_2.load(Ordering::SeqCst));
        assert!(link_b.lends.lock().open.is_empty());
        assert!(remote2.lock_state().lends.is_empty());

        let row2: (Option<String>, Option<String>) = link_b
            .run_state
            .read(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT cut_reason, cut_at FROM raw_cdp_attaches WHERE attach_id = ?1",
                )?;
                stmt.query_row(["bh-cdp-detached-reconnect-race"], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
            })
            .await
            .expect("read second raw_cdp_attaches row");
        assert_eq!(row2.0.as_deref(), Some("unconfirmed"));
        assert!(row2.1.is_some());

        link_b.shutdown().await;
    });
}

/// Regression for R5 B3: generation-pinned `on_link_lost_if` / `hold_pause_if`
/// and unconditional `end_lent_if` in `handle_personal_reconnect` ensure a
/// stale gen-1 `on_transport_lost(1)` never clobbers a live gen-2 `Lent` state
/// and never suppresses a genuine gen-2 offline Human pause.
///
/// Covers: `story:3-44`, `story:3-45`, `story:5-111`
#[test]
fn stale_on_transport_lost_never_clobbers_gen2_lent_or_suppresses_gen2_offline_pause() {
    use goodfetch_protocol::catalog::PROTOCOL_VERSION;

    use super::negotiation::NegotiatedProtocol;
    use super::personal::AcceptedPersonalHost;

    fn spawn_ok_run_start_peer(
        peer: goodfetch_engine::transport::Connection,
        tasks: &tokio_util::task::TaskTracker,
    ) {
        tasks.spawn(async move {
            let (reader, mut writer) = peer.split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let parsed: Value = serde_json::from_str(&line).expect("jsonrpc line");
                if parsed.get("method").and_then(Value::as_str) == Some(RUN_START.name) {
                    let id = parsed.get("id").cloned().expect("run.start id");
                    let reply = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n");
                    writer.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });
    }

    run_with_context(|run, context| async move {
        let negotiated =
            NegotiatedProtocol::settle(PROTOCOL_VERSION, PROTOCOL_VERSION).expect("same minor");

        // --- Exploit 1: gen-2 Lent preserved across stale on_transport_lost(1) ---
        let (remote, link, _peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        let gen2 = TransportGeneration(2);
        link.tracker.set_lifecycle(SessionState::Lent).await;
        assert!(
            link.register_remote_lend(
                "bh-lend-b3-1".to_owned(),
                "p1.lend-1".to_owned(),
                "bh-page-b3-1".to_owned(),
                None,
                None,
                gen1,
            )
            .await
        );
        // Simulate gen-1 lends already drained before gen-2 reconnect runs
        // (so `attach_connection(2)` returns `dropped = []`).
        {
            let mut calls = link.calls.lock();
            if let Some(prev) = calls.detach_generation(gen1) {
                prev.transport_shutdown.cancel();
            }
            let _ = link.lends.lock().clear_all_for_lost_generation(gen1);
        }

        let (peer2, link2) = in_memory_pair().await;
        let peer2_tasks = tokio_util::task::TaskTracker::new();
        spawn_ok_run_start_peer(peer2, &peer2_tasks);
        peer2_tasks.close();

        link.handle_personal_reconnect(
            AcceptedPersonalHost {
                connection: link2,
                negotiated: negotiated.clone(),
            },
            Arc::clone(&remote),
        )
        .await;
        assert_eq!(
            link.tracker.state().await,
            SessionState::Open,
            "handle_personal_reconnect must exit stale Lent even when dropped was empty"
        );

        // Open live gen-2 lend and enter Lent.
        assert!(
            link.register_remote_lend(
                "bh-lend-b3-2".to_owned(),
                "p1.lend-2".to_owned(),
                "bh-page-b3-2".to_owned(),
                None,
                None,
                gen2,
            )
            .await
        );
        link.tracker.set_lifecycle(SessionState::Lent).await;

        // Predicate check + stale gen-1 `on_transport_lost(1)` must leave gen-2 Lent untouched.
        assert_eq!(
            link.tracker
                .on_link_lost_if(|| false)
                .await
                .expect("false predicate returns Ok(None)"),
            None
        );
        link.on_transport_lost(gen1, &remote).await;
        assert_eq!(
            link.tracker.state().await,
            SessionState::Lent,
            "stale gen-1 on_transport_lost must never clobber live gen-2 Lent"
        );
        assert_eq!(link.tracker.pause_reason().await, None);
        assert!(!run.progress.is_paused());

        link.shutdown().await;
        peer2_tasks.wait().await;

        // --- Exploit 2: stale gen-1 loss does not suppress gen-2 offline Human pause ---
        let (remote_b, link_b, _peer_b1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        link_b.tracker.set_lifecycle(SessionState::Lent).await;
        {
            let mut calls = link_b.calls.lock();
            if let Some(prev) = calls.detach_generation(gen1) {
                prev.transport_shutdown.cancel();
            }
            let _ = link_b.lends.lock().clear_all_for_lost_generation(gen1);
        }
        let (peer_b2, link_b2) = in_memory_pair().await;
        let peer_b2_tasks = tokio_util::task::TaskTracker::new();
        spawn_ok_run_start_peer(peer_b2, &peer_b2_tasks);
        peer_b2_tasks.close();

        link_b
            .handle_personal_reconnect(
                AcceptedPersonalHost {
                    connection: link_b2,
                    negotiated,
                },
                Arc::clone(&remote_b),
            )
            .await;
        assert_eq!(link_b.tracker.state().await, SessionState::Open);

        // Detach gen-2 transport (`calls.transport == None`), then deliver
        // stale gen-1 loss FIRST, followed by real gen-2 loss.
        if let Some(prev) = link_b.calls.lock().detach_generation(gen2) {
            prev.transport_shutdown.cancel();
        }
        link_b.on_transport_lost(gen1, &remote_b).await;
        assert_eq!(
            link_b.tracker.state().await,
            SessionState::Open,
            "stale gen-1 loss after gen-2 detach must not transition tracker"
        );
        assert_eq!(link_b.tracker.pause_reason().await, None);
        assert!(!run.progress.is_paused());

        link_b.on_transport_lost(gen2, &remote_b).await;
        assert!(
            matches!(link_b.tracker.state().await, SessionState::Offline(_)),
            "gen-2 loss must transition tracker to Offline"
        );
        assert_eq!(
            link_b.tracker.pause_reason().await,
            Some(OFFLINE_PAUSE_REASON)
        );
        assert!(
            run.progress.is_paused(),
            "gen-2 offline loss must hold an active offline Human pause on run.progress"
        );

        link_b.shutdown().await;
        peer_b2_tasks.wait().await;
    });
}

/// Regression for R5 B4: generation- and shutdown-pinned lend registration,
/// `$/attach_cut`, in-flight `PendingRemoteLendGuard`, `remote_lends` cleanup,
/// and post-shutdown `attach_connection` rejection.
///
/// Covers: `story:3-44`, `story:3-45`
#[test]
fn generation_pinned_lends_reject_stale_register_attach_cut_shutdown_and_dropped_inflight_lends() {
    use crate::sync::{AtomicBool, Ordering};
    use goodfetch_engine::lease::{
        ATTACH_CUT_NOTIFICATION, AttachCutNotice, AttachLeaseSignal, AttachReservation,
    };
    use goodfetch_protocol::page::lend::AttachCutReason;
    use tokio::io::AsyncReadExt as _;

    run_with_context(|run, context| async move {
        let (remote, link, _peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        let gen2 = TransportGeneration(2);
        let (_peer2, link2) = in_memory_pair().await;
        let _ = link.attach_connection(link2, Arc::clone(&remote));

        // --- B4.1: stale gen-1 register_remote_lend never steals gen-2 early_cuts
        // or pollutes gen-2 recently_closed ---
        let gen2_early = AttachCutNotice {
            cdp_endpoint_id: "p1.lend-1".to_owned(),
            page_id: "p1".to_owned(),
            session_id: "s1".to_owned(),
            reason: AttachCutReason::LeaseLost,
            work_item_id: Some("wi-gen2".to_owned()),
        };
        link.handle_attach_cut(gen2, "p1.lend-1".to_owned(), None, gen2_early)
            .await;
        assert!(link.lends.lock().early_cuts.contains_key("p1.lend-1"));

        assert!(
            !link
                .register_remote_lend(
                    "bh-lend-1".to_owned(),
                    "p1.lend-1".to_owned(),
                    "bh-p1".to_owned(),
                    None,
                    None,
                    gen1,
                )
                .await
        );
        let cut_reason_1: Option<String> = link
            .run_state
            .read(|conn| {
                conn.prepare_cached("SELECT cut_reason FROM raw_cdp_attaches WHERE attach_id = ?1")?
                    .query_row(["bh-lend-1"], |row| row.get(0))
            })
            .await
            .expect("read bh-lend-1 cut_reason");
        assert_eq!(cut_reason_1.as_deref(), Some("unconfirmed"));
        assert!(
            link.lends.lock().early_cuts.contains_key("p1.lend-1"),
            "stale gen-1 register_remote_lend must leave gen-2 early_cuts untouched"
        );

        // Stale gen-1 register_remote_lend on `p1.lend-2` must not pollute recently_closed.
        assert!(
            !link
                .register_remote_lend(
                    "bh-lend-1b".to_owned(),
                    "p1.lend-2".to_owned(),
                    "bh-p1".to_owned(),
                    None,
                    None,
                    gen1,
                )
                .await
        );
        assert!(!link.lends.lock().is_recently_closed("p1.lend-2"));
        link.handle_attach_cut(
            gen2,
            "p1.lend-2".to_owned(),
            None,
            AttachCutNotice {
                cdp_endpoint_id: "p1.lend-2".to_owned(),
                page_id: "p1".to_owned(),
                session_id: "s1".to_owned(),
                reason: AttachCutReason::LeaseLost,
                work_item_id: Some("wi-gen2-b".to_owned()),
            },
        )
        .await;
        assert!(
            link.lends.lock().early_cuts.contains_key("p1.lend-2"),
            "gen-2 early cut for p1.lend-2 must still be buffered"
        );
        assert!(
            !link
                .register_remote_lend(
                    "bh-lend-2b".to_owned(),
                    "p1.lend-2".to_owned(),
                    "bh-p1".to_owned(),
                    None,
                    None,
                    gen2,
                )
                .await
        );
        let cut_reason_2b: Option<String> = link
            .run_state
            .read(|conn| {
                conn.prepare_cached("SELECT cut_reason FROM raw_cdp_attaches WHERE attach_id = ?1")?
                    .query_row(["bh-lend-2b"], |row| row.get(0))
            })
            .await
            .expect("read bh-lend-2b cut_reason");
        assert_eq!(cut_reason_2b.as_deref(), Some("lease_lost"));

        // --- B4.2: stale LinkReader(1) $/attach_cut never cuts live gen-2 lend ---
        let (_tx, rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let dropped = Arc::new(AtomicBool::new(false));
        let reservation = AttachReservation::with_commit(
            "wi-live-gen2".to_owned(),
            rx.clone(),
            None,
            DropFlag(Arc::clone(&dropped)),
        );
        {
            let mut state = remote.lock_state();
            state.lends.insert(
                "bh-lend-2".to_owned(),
                (Arc::clone(&link), gen2, "p1.lend-live".to_owned()),
            );
            state.remote_lends.insert(
                (link.link_id, "p1.lend-live".to_owned(), gen2),
                "bh-lend-2".to_owned(),
            );
        }
        assert!(
            link.register_remote_lend(
                "bh-lend-2".to_owned(),
                "p1.lend-live".to_owned(),
                "bh-p1".to_owned(),
                Some(reservation),
                Some(rx),
                gen2,
            )
            .await
        );
        let (out1, _out1_rx) = mpsc::channel::<Outbound>(8);
        let reader1 = test_link_reader(&link, &remote, gen1, out1);
        let cut_frame = wire::notification_line(
            ATTACH_CUT_NOTIFICATION,
            &AttachCutNotice {
                cdp_endpoint_id: "p1.lend-live".to_owned(),
                page_id: "p1".to_owned(),
                session_id: "s1".to_owned(),
                reason: AttachCutReason::LeaseLost,
                work_item_id: Some("wi-stale-cut".to_owned()),
            },
        );
        reader1.dispatch(cut_frame).await;
        assert!(
            link.lends.lock().open.contains_key("bh-lend-2"),
            "stale LinkReader(1) $/attach_cut must not cut live gen-2 lend"
        );
        assert!(
            !dropped.load(Ordering::SeqCst),
            "stale LinkReader(1) $/attach_cut must not drop gen-2 AttachReservation"
        );
        assert!(!link.lends.lock().is_recently_closed("p1.lend-live"));
        assert!(!link.lends.lock().early_cuts.contains_key("p1.lend-live"));

        // --- B4.3: in-flight lends & remote_lends swept on reconnect, guard drop, and shutdown ---
        {
            let mut state = remote.lock_state();
            state.lends.insert(
                "bh-inflight-gen2".to_owned(),
                (Arc::clone(&link), gen2, "p1.lend-1".to_owned()),
            );
            state.remote_lends.insert(
                (link.link_id, "p1.lend-1".to_owned(), gen2),
                "bh-inflight-gen2".to_owned(),
            );
        }
        let (_peer3, link3) = in_memory_pair().await;
        let _ = link.attach_connection(link3, Arc::clone(&remote));
        let gen3 = TransportGeneration(3);
        {
            let mut state = remote.lock_state();
            assert!(
                !state.lends.contains_key("bh-inflight-gen2"),
                "attach_connection(gen > 1) must sweep in-flight remote.state.lends"
            );
            assert!(
                !state
                    .remote_lends
                    .contains_key(&(link.link_id, "p1.lend-1".to_owned(), gen2)),
                "attach_connection(gen > 1) must sweep remote_lends for retired generation"
            );
            let fresh_local = state.intern_lend(&link, gen3, "p1.lend-1");
            assert_ne!(fresh_local, "bh-inflight-gen2");
            assert!(state.lends.contains_key(&fresh_local));
        }

        // Dropping `finish_page_lend` mid-`commit.await` triggers `PendingRemoteLendGuard`.
        let (commit_tx, commit_rx) =
            oneshot::channel::<Result<(), goodfetch_engine::run_state::RunStateError>>();
        let (_sig_tx, sig_rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let reservation_drop = AttachReservation::with_commit(
            "wi-drop-inflight".to_owned(),
            sig_rx.clone(),
            Some(Box::pin(async move { commit_rx.await.unwrap_or(Ok(())) })),
            DropFlag(Arc::new(AtomicBool::new(false))),
        );
        let dropped_local = {
            let mut state = remote.lock_state();
            state.intern_lend(&link, gen3, "p1.lend-drop")
        };
        assert!(remote.lock_state().lends.contains_key(&dropped_local));
        {
            let mut fut = Box::pin(remote.finish_page_lend(
                &link,
                gen3,
                Some(InternedLend {
                    local_eid: dropped_local.clone(),
                    remote_eid: "p1.lend-drop".to_owned(),
                    mapped: true,
                }),
                Some("bh-p1".to_owned()),
                Some(reservation_drop),
                Some(sig_rx),
            ));
            // Poll once so `finish_page_lend` arms `PendingRemoteLendGuard` and suspends on `commit.await`.
            let _ = tokio::time::timeout(Duration::from_millis(10), &mut fut).await;
            drop(fut);
        }
        drop(commit_tx);
        assert!(
            !remote.lock_state().lends.contains_key(&dropped_local),
            "dropping finish_page_lend must prune remote.state.lends via PendingRemoteLendGuard"
        );
        assert!(
            !remote.lock_state().remote_lends.contains_key(&(
                link.link_id,
                "p1.lend-drop".to_owned(),
                gen3
            )),
            "dropping finish_page_lend must prune remote_lends via PendingRemoteLendGuard"
        );

        // Post-shutdown `attach_connection` refuses new transport and closes peer immediately.
        link.shutdown().await;
        let gen_before = link.calls.lock().next_generation;
        let (peer4, link4) = in_memory_pair().await;
        let _ = link.attach_connection(link4, Arc::clone(&remote));
        assert!(
            link.calls.lock().transport.is_none(),
            "attach_connection after shutdown must leave transport None"
        );
        assert_eq!(
            link.calls.lock().next_generation,
            gen_before,
            "attach_connection after shutdown must not advance next_generation"
        );
        let (mut peer4_reader, _peer4_writer) = peer4.split();
        let mut buf = [0_u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), peer4_reader.read(&mut buf))
            .await
            .expect("peer4 read must not hang")
            .expect("peer4 read");
        assert_eq!(n, 0, "peer4 must immediately see EOF");
    });
}

#[test]
fn stale_gen1_page_lend_reply_never_collides_with_or_deletes_live_gen2_lend() {
    use crate::sync::{AtomicBool, Ordering};
    use goodfetch_engine::lease::{
        ATTACH_CUT_NOTIFICATION, AttachCutNotice, AttachLeaseSignal, AttachReservation,
    };
    use goodfetch_protocol::audit::LENT_PAGE_ENDED;
    use goodfetch_protocol::page::lend::AttachCutReason;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;

    run_with_context(|run, context| async move {
        let (remote, link, _peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        let gen2 = TransportGeneration(2);
        let (_peer2, link2) = in_memory_pair().await;
        let _ = link.attach_connection(link2, Arc::clone(&remote));
        link.tracker.set_lifecycle(SessionState::Open).await;

        // --- B1 Ordering A: gen 2 opens "p1.lend-1" BEFORE delayed gen-1 reply runs ---
        let mut gen2_reply = json!({ "cdp_endpoint_id": "p1.lend-1" });
        let (_, gen2_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen2,
            false,
            None,
            &mut gen2_reply,
        );
        let gen2_local_eid = gen2_reply["cdp_endpoint_id"]
            .as_str()
            .expect("gen2 local eid")
            .to_owned();
        let (_tx2, rx2) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let gen2_dropped = Arc::new(AtomicBool::new(false));
        let gen2_res = AttachReservation::with_commit(
            "wi-gen2-live".to_owned(),
            rx2.clone(),
            None,
            DropFlag(Arc::clone(&gen2_dropped)),
        );
        remote
            .finish_page_lend(
                &link,
                gen2,
                gen2_lent,
                Some("bh-p1".to_owned()),
                Some(gen2_res),
                Some(rx2),
            )
            .await
            .expect("gen2 finish_page_lend");
        assert!(link.lends.lock().open.contains_key(&gen2_local_eid));
        assert_eq!(link.tracker.state().await, SessionState::Lent);

        // Delayed gen-1 `page.lend` reply carries the same remote ID `"p1.lend-1"`.
        let mut gen1_reply = json!({ "cdp_endpoint_id": "p1.lend-1" });
        let (_, gen1_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen1,
            false,
            None,
            &mut gen1_reply,
        );
        assert!(
            !gen1_lent.as_ref().expect("gen1 lent").mapped,
            "stale gen-1 reply must allocate an unmapped fresh ID"
        );
        let gen1_local_eid = gen1_reply["cdp_endpoint_id"]
            .as_str()
            .expect("gen1 local eid")
            .to_owned();
        assert_ne!(
            gen1_local_eid, gen2_local_eid,
            "stale gen-1 reply must never collide with or hand out gen-2's live endpoint ID"
        );
        let (_tx1, rx1) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let gen1_dropped = Arc::new(AtomicBool::new(false));
        let gen1_res = AttachReservation::with_commit(
            "wi-gen1-stale".to_owned(),
            rx1.clone(),
            None,
            DropFlag(Arc::clone(&gen1_dropped)),
        );
        remote
            .finish_page_lend(
                &link,
                gen1,
                gen1_lent,
                Some("bh-p1".to_owned()),
                Some(gen1_res),
                Some(rx1),
            )
            .await
            .expect("gen1 finish_page_lend reconciles cleanly");

        assert!(gen1_dropped.load(Ordering::SeqCst));
        assert!(
            !gen2_dropped.load(Ordering::SeqCst),
            "stale gen-1 lend must not drop gen-2 reservation"
        );
        assert!(
            remote.lock_state().lends.contains_key(&gen2_local_eid),
            "stale gen-1 guard drop must not delete gen-2 from state.lends"
        );
        assert!(
            !remote.lock_state().lends.contains_key(&gen1_local_eid),
            "stale gen-1 local ID must not remain in state.lends"
        );
        assert_eq!(
            remote.try_translate_remote_lend(link.link_id, gen2, "p1.lend-1"),
            Some(gen2_local_eid.clone()),
            "stale gen-1 guard drop must not delete gen-2 reverse mapping"
        );
        let gen2_cut: Option<String> = link
            .run_state
            .read({
                let eid = gen2_local_eid.clone();
                move |conn| {
                    conn.prepare_cached(
                        "SELECT cut_reason FROM raw_cdp_attaches WHERE attach_id = ?1",
                    )?
                    .query_row([eid], |row| row.get(0))
                }
            })
            .await
            .expect("read gen2 cut_reason");
        assert_eq!(
            gen2_cut, None,
            "stale gen-1 lend must not overwrite gen-2 raw_cdp_attaches cut_reason"
        );
        let bogus_audit = link
            .audit
            .entries_after(0)
            .expect("audit")
            .into_iter()
            .any(|e| {
                e.kind == LENT_PAGE_ENDED.name
                    && e.details["cdp_endpoint_id"] == json!(gen2_local_eid)
            });
        assert!(
            !bogus_audit,
            "stale gen-1 lend must not emit LENT_PAGE_ENDED for gen-2's live lend"
        );

        // Gen-2 $/attach_cut must still translate via remote_lends and close cleanly.
        let (out2, _out2_rx) = mpsc::channel::<Outbound>(8);
        let reader2 = test_link_reader(&link, &remote, gen2, out2);
        let cut_frame = wire::notification_line(
            ATTACH_CUT_NOTIFICATION,
            &AttachCutNotice {
                cdp_endpoint_id: "p1.lend-1".to_owned(),
                page_id: "p1".to_owned(),
                session_id: "s1".to_owned(),
                reason: AttachCutReason::LeaseLost,
                work_item_id: Some("wi-gen2-live".to_owned()),
            },
        );
        reader2.dispatch(cut_frame).await;
        assert!(
            !link.lends.lock().open.contains_key(&gen2_local_eid),
            "gen-2 $/attach_cut must still find and close gen-2 lend"
        );
        assert!(gen2_dropped.load(Ordering::SeqCst));

        // --- B1 Ordering B-i: stale gen-1 reply runs AFTER attach_connection(2),
        // BEFORE gen 2 opens the reused remote ID "p1.lend-b" ---
        let mut stale_b_reply = json!({ "cdp_endpoint_id": "p1.lend-b" });
        let (_, stale_b_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen1,
            false,
            None,
            &mut stale_b_reply,
        );
        let stale_b_local = stale_b_reply["cdp_endpoint_id"]
            .as_str()
            .expect("stale_b local")
            .to_owned();
        assert!(!stale_b_lent.as_ref().expect("stale_b lent").mapped);
        assert!(!remote.lock_state().lends.contains_key(&stale_b_local));

        let mut gen2_b_reply = json!({ "cdp_endpoint_id": "p1.lend-b" });
        let (_, gen2_b_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen2,
            false,
            None,
            &mut gen2_b_reply,
        );
        let gen2_b_local = gen2_b_reply["cdp_endpoint_id"]
            .as_str()
            .expect("gen2_b local")
            .to_owned();
        assert_ne!(gen2_b_local, stale_b_local);
        remote
            .finish_page_lend(
                &link,
                gen2,
                gen2_b_lent,
                Some("bh-p1".to_owned()),
                None,
                None,
            )
            .await
            .expect("gen2_b finish_page_lend");
        remote
            .finish_page_lend(
                &link,
                gen1,
                stale_b_lent,
                Some("bh-p1".to_owned()),
                None,
                None,
            )
            .await
            .expect("stale_b finish_page_lend");
        assert!(remote.lock_state().lends.contains_key(&gen2_b_local));
        assert_eq!(
            remote.try_translate_remote_lend(link.link_id, gen2, "p1.lend-b"),
            Some(gen2_b_local.clone())
        );

        // --- B1 Ordering B-ii + N3: gen 2 interns "p1.lend-c" while active, stalls on
        // commit.await, gen 3 attaches and opens "p1.lend-c", then gen 2's commit fails:
        // gen 2's guard drop & call_for_generation(gen2) must neither delete gen 3's
        // lend nor send CDP_ENDPOINT_CLOSE over gen 3's wire ---
        let mut stalled_reply = json!({ "cdp_endpoint_id": "p1.lend-c" });
        let (_, stalled_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen2,
            false,
            None,
            &mut stalled_reply,
        );
        let (commit_tx, commit_rx) =
            oneshot::channel::<Result<(), goodfetch_engine::run_state::RunStateError>>();
        let (_sig_tx, sig_rx) = tokio::sync::watch::channel(AttachLeaseSignal::Active {
            remaining: Duration::from_secs(30),
        });
        let stalled_res = AttachReservation::with_commit(
            "wi-gen2-c".to_owned(),
            sig_rx.clone(),
            Some(Box::pin(async move {
                commit_rx.await.unwrap_or_else(|_| {
                    Err(goodfetch_engine::run_state::RunStateError::Sqlite {
                        path: std::path::PathBuf::from("test-run.sqlite"),
                        message: "simulated fail".to_owned(),
                    })
                })
            })),
            DropFlag(Arc::new(AtomicBool::new(false))),
        );
        let mut stalled_fut = Box::pin(remote.finish_page_lend(
            &link,
            gen2,
            stalled_lent,
            Some("bh-p1".to_owned()),
            Some(stalled_res),
            Some(sig_rx),
        ));
        let _ = tokio::time::timeout(Duration::from_millis(10), &mut stalled_fut).await;

        let (peer3, link3) = in_memory_pair().await;
        let _ = link.attach_connection(link3, Arc::clone(&remote));
        let gen3 = TransportGeneration(3);
        let mut reconnected_reply = json!({ "cdp_endpoint_id": "p1.lend-c" });
        let (_, reconnected_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen3,
            false,
            None,
            &mut reconnected_reply,
        );
        let reconnected_local = reconnected_reply["cdp_endpoint_id"]
            .as_str()
            .expect("reconnected local")
            .to_owned();
        remote
            .finish_page_lend(
                &link,
                gen3,
                reconnected_lent,
                Some("bh-p1".to_owned()),
                None,
                None,
            )
            .await
            .expect("reconnected finish_page_lend");

        // Now fail gen 2's commit: PendingRemoteLendGuard(gen2) drops and
        // call_for_generation(gen2, cdp_endpoint.close) must NOT touch gen 3.
        let _ = commit_tx.send(Err(goodfetch_engine::run_state::RunStateError::Sqlite {
            path: std::path::PathBuf::from("test-run.sqlite"),
            message: "commit failed after reconnect".to_owned(),
        }));
        let err = stalled_fut
            .await
            .expect_err("gen2 commit failure returns RUN_STATE_UNAVAILABLE");
        assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
        assert!(
            remote.lock_state().lends.contains_key(&reconnected_local),
            "gen-2 PendingRemoteLendGuard drop must not remove gen-3 state.lends entry"
        );
        assert_eq!(
            remote.try_translate_remote_lend(link.link_id, gen3, "p1.lend-c"),
            Some(reconnected_local),
            "gen-2 PendingRemoteLendGuard drop must not remove gen-3 remote_lends entry"
        );

        link.shutdown().await;
        let (mut peer3_reader, _peer3_writer) = peer3.split();
        let mut written_to_gen3 = Vec::new();
        peer3_reader
            .read_to_end(&mut written_to_gen3)
            .await
            .expect("read peer3");
        assert!(
            written_to_gen3.is_empty(),
            "stale gen-2 commit cleanup must never write cdp_endpoint.close onto gen-3 transport, got: {}",
            String::from_utf8_lossy(&written_to_gen3)
        );
    });
}

#[test]
fn stale_gen1_apply_offline_effect_never_calls_host_back_and_never_wipes_gen2_lends() {
    use goodfetch_protocol::catalog::PROTOCOL_VERSION;

    use super::negotiation::NegotiatedProtocol;
    use super::personal::AcceptedPersonalHost;

    run_with_context(|run, context| async move {
        let (remote, link, _peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        let gen2 = TransportGeneration(2);
        link.tracker.set_lifecycle(SessionState::Open).await;

        // Gen 1 legitimately transitions Open -> Offline BEFORE gen 2 attaches.
        let _effect = link
            .tracker
            .on_link_lost_if(|| {
                !link.shutdown.is_cancelled() && !link.calls.lock().has_newer_generation(gen1)
            })
            .await
            .expect("personal Open transitions to Offline")
            .expect("gen 1 predicate held before gen 2 attached");
        assert!(matches!(
            link.tracker.state().await,
            SessionState::Offline(_)
        ));

        // Gen 2 connects, but `run.start` fails with a JSON-RPC error so the
        // connection stays open while `handle_personal_reconnect` returns early
        // intentionally leaving the Session `Offline`.
        let (peer2, link2) = in_memory_pair().await;
        let peer2_tasks = tokio_util::task::TaskTracker::new();
        peer2_tasks.spawn(async move {
            let (reader, mut writer) = peer2.split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let parsed: Value = serde_json::from_str(&line).expect("jsonrpc line");
                if parsed.get("method").and_then(Value::as_str) == Some(RUN_START.name) {
                    let id = parsed.get("id").cloned().expect("run.start id");
                    let reply = format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"run.start failed\",\"data\":{{\"code\":\"internal_error\",\"retryable\":false,\"details\":{{}}}}}}}}\n"
                    );
                    writer.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });
        peer2_tasks.close();

        let negotiated =
            NegotiatedProtocol::settle(PROTOCOL_VERSION, PROTOCOL_VERSION).expect("same minor");
        link.handle_personal_reconnect(
            AcceptedPersonalHost {
                connection: link2,
                negotiated,
            },
            Arc::clone(&remote),
        )
        .await;
        assert!(link.calls.lock().is_generation_active(gen2));
        assert!(
            matches!(link.tracker.state().await, SessionState::Offline(_)),
            "failed start_remote_run must leave tracker Offline"
        );

        // Stale gen-1 `apply_offline_effect(gen1)` must NOT flip tracker to Open!
        link.apply_offline_effect(gen1).await;
        assert!(
            matches!(link.tracker.state().await, SessionState::Offline(_)),
            "superseded apply_offline_effect must never prematurely call on_host_back(true) while gen-2 setup is pending or failed"
        );
        assert_eq!(
            link.tracker.pause_reason().await,
            Some(OFFLINE_PAUSE_REASON),
            "offline pause_reason must remain set until handle_personal_reconnect succeeds"
        );
        assert!(
            !run.progress.is_paused(),
            "superseded apply_offline_effect must not attach a stale PauseHeld"
        );

        // Open a live gen-2 lend and verify gen-1 `drop_lends_for_link_through(gen1)`
        // and `on_transport_lost(gen1)` NEVER wipe gen-2's live lends.
        let mut gen2_reply = json!({ "cdp_endpoint_id": "p1.lend-live-gen2" });
        let (_, gen2_lent) = remote.record_forwarded_result(
            &PAGE_LEND,
            &RouteKey::Page(PageId("bh-p1".to_owned())),
            &link,
            gen2,
            false,
            None,
            &mut gen2_reply,
        );
        let gen2_local = gen2_reply["cdp_endpoint_id"]
            .as_str()
            .expect("gen2 local")
            .to_owned();
        remote
            .finish_page_lend(&link, gen2, gen2_lent, Some("bh-p1".to_owned()), None, None)
            .await
            .expect("gen2 finish_page_lend");

        // Also seed a lingering gen-1 entry to prove `drop_lends_for_link_through(gen1)`
        // prunes <= gen1 while preserving gen2.
        {
            let mut state = remote.lock_state();
            state.lends.insert(
                "bh-stale-gen1".to_owned(),
                (Arc::clone(&link), gen1, "p1.lend-live-gen2".to_owned()),
            );
            state.remote_lends.insert(
                (link.link_id, "p1.lend-live-gen2".to_owned(), gen1),
                "bh-stale-gen1".to_owned(),
            );
        }
        remote.drop_lends_for_link_through(&link, gen1);
        link.on_transport_lost(gen1, &remote).await;

        assert!(
            !remote.lock_state().lends.contains_key("bh-stale-gen1"),
            "drop_lends_for_link_through(gen1) must remove gen-1 lends"
        );
        assert!(
            remote.lock_state().lends.contains_key(&gen2_local),
            "gen-1 drop/loss must never wipe live gen-2 state.lends"
        );
        assert_eq!(
            remote.try_translate_remote_lend(link.link_id, gen2, "p1.lend-live-gen2"),
            Some(gen2_local),
            "gen-1 drop/loss must never wipe live gen-2 remote_lends"
        );

        link.shutdown().await;
        peer2_tasks.wait().await;
    });
}
