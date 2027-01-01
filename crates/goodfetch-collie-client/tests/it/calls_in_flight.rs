//! The engine's cap on calls in flight, kept by the Client (ADR 0038's
//! note of 2026-11-21; issue 3189): `hello`'s result says how many calls
//! one Connection keeps in flight, the Connection sends at most that many
//! at once and queues the rest in the order they were made, a queued call
//! keeps its own timeout and cancellation without being sent, and the
//! queue is bounded by `connection.max_pending_calls` and
//! `connection.max_queued_write_bytes`, past which a call fails at once
//! with `connection_overloaded`. Over a peer the test plays on the
//! in-memory network, on the paused clock, which moves only once the
//! Client has nothing left to do.

use std::collections::VecDeque;
use std::future::{Future, IntoFuture as _};
use std::io;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use goodfetch_collie_client::transport::{Dial, Endpoint, ExposedDaemon, Link, Network};
use goodfetch_collie_client::{
    ClientConnection, ConnectTimeout, ConnectionRuntime, Error, ErrorCode, ListenerQueue, Reply,
    events,
};
use goodfetch_protocol::connection::{
    CANCEL, ConnectionOverloadedDetails, DeadlineExceededDetails, ENGINE_PANICKED, HelloParams,
    OverloadedBound, TOO_MANY_CALLS, WaitedFor,
};
use goodfetch_protocol::engine::ENGINE_INFO;
use goodfetch_protocol::events::ListenerEventsLostDetails;
use goodfetch_protocol::page::PAGE_GOTO;
use goodfetch_protocol::settings::{RunOrigin, SettingInvalidDetails, SettingsLayer};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio::sync::mpsc;

use crate::connection::{hello, reply, said, scripted};

/// The engine's own cap: as many calls in flight as it serves on one
/// Connection.
const CAP: usize = 256;

/// What the peer reads of the Connection.
type PeerLines = Lines<BufReader<ReadHalf<DuplexStream>>>;

/// What the peer writes to the Connection.
type PeerWriter = WriteHalf<DuplexStream>;

/// How long the peer waits for another line before it takes the Client
/// to have sent all it can: on the paused clock, the time passes only
/// once the Client waits on nothing but the peer.
const IDLE: Duration = Duration::from_millis(1);

/// What the engine answers `hello` with when it keeps `cap` calls in
/// flight.
fn capped(cap: usize) -> Value {
    let mut said = said();
    said["max_calls_in_flight"] = json!(cap);
    said
}

/// A Rust program's `hello` with the Connection's own `settings`.
fn hello_with(settings: Value) -> HelloParams {
    let mut hello = hello();
    hello.settings = serde_json::from_value(settings).unwrap();
    hello
}

/// The `too_many_calls` the engine refuses the request `line` with.
fn too_many(line: &str) -> Vec<u8> {
    let request: Value = serde_json::from_str(line).unwrap();
    let mut answer = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": {
            "code": TOO_MANY_CALLS.group.json_rpc_class(),
            "message": "the Connection already holds as many calls in flight as the engine serves",
            "data": { "code": TOO_MANY_CALLS.name, "retryable": TOO_MANY_CALLS.retryable, "max": CAP },
        },
    }))
    .unwrap();
    answer.push(b'\n');
    answer
}

/// What a peer read once its Client closed: each message's method and
/// its params' `index`, in the order read, and how many requests it
/// refused.
#[derive(Debug, Default, PartialEq, Eq)]
struct Read {
    requests: Vec<(String, Option<u64>)>,
    refused: usize,
}

/// Plays an engine that keeps `cap` calls in flight after answering
/// `hello` with `said`: a request read while `cap` wait is refused with
/// `too_many_calls`, and the oldest is answered once the Client has sent
/// all it can, until the Client closes. Signals `first_read`
/// once it holds the first request after `hello`.
async fn serve(
    incoming: crate::connection::Incoming,
    said: Value,
    cap: usize,
    mut first_read: Option<tokio::sync::oneshot::Sender<()>>,
) -> Read {
    let (mut lines, mut writer) = incoming.accept().await;
    let hello = lines.next_line().await.unwrap().unwrap();
    writer.write_all(&reply(&hello, &said)).await.unwrap();
    let mut held: VecDeque<String> = VecDeque::new();
    let mut read = Read::default();
    loop {
        let line = if held.is_empty() {
            lines.next_line().await.unwrap()
        } else if let Ok(line) = tokio::time::timeout(IDLE, lines.next_line()).await {
            line.unwrap()
        } else {
            let oldest = held.pop_front().unwrap();
            writer.write_all(&reply(&oldest, &json!({}))).await.unwrap();
            continue;
        };
        let Some(line) = line else { break };
        let request: Value = serde_json::from_str(&line).unwrap();
        read.requests.push((
            request["method"].as_str().unwrap().to_owned(),
            request["params"]["index"].as_u64(),
        ));
        if request.get("id").is_none() {
            // A notification, such as `$/cancel`, which nothing answers.
            continue;
        }
        if held.len() >= cap {
            read.refused += 1;
            writer.write_all(&too_many(&line)).await.unwrap();
        } else {
            held.push_back(line);
            if let Some(sent) = first_read.take() {
                sent.send(()).unwrap();
            }
        }
    }
    writer.shutdown().await.unwrap();
    read
}

/// Opens a Connection over `network` with `hello`, runs `calls` on it,
/// then closes it.
async fn on_connection<T>(
    network: &Network,
    hello: HelloParams,
    calls: impl AsyncFnOnce(&ClientConnection) -> T,
) -> T {
    let (connection, _) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        network,
        &Endpoint::InMemory,
        hello,
    )
    .await
    .unwrap();
    let done = calls(&connection).await;
    connection.close().await.unwrap();
    done
}

/// Awaits every reply at once, each first polled, so sent, in the order
/// given, which is the order the calls were made.
async fn all<T>(mut replies: Vec<Reply<T>>) -> Vec<Result<T, Error>> {
    let mut answered: Vec<Option<Result<T, Error>>> = replies.iter().map(|_| None).collect();
    std::future::poll_fn(|context| {
        for (reply, answered) in replies.iter_mut().zip(&mut answered) {
            if answered.is_none()
                && let Poll::Ready(outcome) = reply.as_mut().poll(context)
            {
                *answered = Some(outcome);
            }
        }
        if answered.iter().all(Option::is_some) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    answered.into_iter().map(Option::unwrap).collect()
}

/// The `engine.info` call numbered `index` in its params.
fn numbered(connection: &ClientConnection, index: u64) -> Reply<Value> {
    connection
        .call::<Value>(ENGINE_INFO.name, &json!({ "index": index }))
        .into_future()
}

/// 300 calls started at once against an engine that keeps [`CAP`] in
/// flight: what they ended with, and what the engine read.
fn three_hundred_at_once() -> (Vec<Result<Value, Error>>, Read) {
    let (network, incoming) = scripted();
    goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            all((0..300).map(|index| numbered(connection, index)).collect()).await
        });
        tokio::join!(client, serve(incoming, capped(CAP), CAP, None))
    })
}

/// 300 calls started at once on one Connection all get their answers,
/// and none is refused with `too_many_calls`: the Client sends at most
/// the engine's cap and queues the rest (AC 1).
#[test]
fn three_hundred_calls_at_once_all_get_answers_and_none_too_many_calls() {
    let (outcomes, read) = three_hundred_at_once();

    let failed: Vec<&Error> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .collect();
    assert_eq!((failed.len(), read.refused), (0, 0), "{failed:?}");
}

/// The calls the Client queued leave the queue in the order they were
/// made (AC 4).
#[test]
fn queued_calls_leave_the_queue_in_the_order_they_were_made() {
    let (_, read) = three_hundred_at_once();

    let indexes: Vec<Option<u64>> = read.requests.iter().map(|(_, index)| *index).collect();
    assert_eq!(indexes, (0..300).map(Some).collect::<Vec<_>>());
}

/// A queued call whose own timeout passes before a place frees fails with
/// `deadline_exceeded`, waiting for `calls_in_flight`, its limit the call's
/// `timeout`, and is never sent (AC 2).
///
/// Covers: `error:deadline_exceeded`
#[test]
fn a_queued_call_past_its_timeout_fails_with_it_and_is_never_sent() {
    let (network, incoming) = scripted();
    let (outcomes, read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            let first = numbered(connection, 0);
            let waiting = connection
                .call::<Value>(ENGINE_INFO.name, &json!({ "index": 1 }))
                .timeout(Duration::from_millis(5))
                .into_future();
            all(vec![first, waiting]).await
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &capped(1))).await.unwrap();
            // Holds the one place past the queued call's timeout.
            let first = lines.next_line().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            writer.write_all(&reply(&first, &json!({}))).await.unwrap();
            let request: Value = serde_json::from_str(&first).unwrap();
            let mut read = vec![request["params"]["index"].as_u64()];
            read.extend(serve_answered(lines, writer).await);
            read
        };
        tokio::join!(client, peer)
    });

    let Err(failure) = &outcomes[1] else {
        panic!("{outcomes:?}");
    };
    let details: DeadlineExceededDetails = failure.details().unwrap();
    assert_eq!(
        (
            failure.code(),
            details.waited_for,
            details.limit.key.as_str(),
            details.limit.value.clone(),
            details.limit.layer,
            details.limit.origin,
            outcomes[0].is_ok(),
            read,
        ),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            WaitedFor::CALLS_IN_FLIGHT,
            "timeout",
            json!(5),
            SettingsLayer::Run,
            Some(RunOrigin::Argument),
            true,
            vec![Some(0)],
        )
    );
}

/// A queued call its caller stops waiting for, by dropping its future,
/// leaves the queue unsent: neither it nor its `$/cancel` reaches the
/// engine (AC 2).
#[test]
fn a_cancelled_queued_call_is_never_sent() {
    let (network, incoming) = scripted();
    let (answered, read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            let first = numbered(connection, 0);
            // Boxed, so dropping it drops the call.
            let mut dropped = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 1 }))
                .into_future();
            let mut first = pin!(first);
            std::future::poll_fn(|context| {
                assert!(first.as_mut().poll(context).is_pending());
                assert!(dropped.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;
            drop(dropped);
            first.await
        });
        tokio::join!(client, serve(incoming, capped(1), 1, None))
    });

    assert_eq!(
        (answered.is_ok(), read.requests),
        (true, vec![(ENGINE_INFO.name.to_owned(), Some(0))])
    );
}

/// A queued call of an operation the engine cannot cancel, dropped by its
/// caller, is never sent either, and no longer counts against
/// `connection.max_pending_calls`: the call made after it is taken and
/// sent in its place (AC 2).
///
/// Covers: `setting:connection.max_pending_calls`
#[test]
fn a_dropped_queued_call_the_engine_cannot_cancel_is_never_sent_nor_held() {
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { "max_pending_calls": 2 } });
    let (answered, read) = goodfetch_test_support::runtime().block_on(async {
        let (sent, heard) = tokio::sync::oneshot::channel();
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let mut first = numbered(connection, 0);
            let mut dropped = numbered(connection, 1);
            std::future::poll_fn(|context| {
                assert!(first.as_mut().poll(context).is_pending());
                assert!(dropped.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;
            heard.await.unwrap();
            drop(dropped);
            all(vec![first, numbered(connection, 2)]).await
        });
        tokio::join!(client, serve(incoming, capped(1), 1, Some(sent)))
    });

    let indexes: Vec<Option<u64>> = read.requests.iter().map(|(_, index)| *index).collect();
    assert_eq!(
        (answered.iter().all(Result::is_ok), indexes),
        (true, vec![Some(0), Some(2)]),
        "{answered:?}"
    );
}

/// A sent call its caller cancels, by dropping its future, no longer
/// counts against `connection.max_pending_calls`, though it keeps its
/// place in flight until the engine answers it: the next call is taken.
///
/// Covers: `setting:connection.max_pending_calls`
#[rstest::rstest]
#[case::one_place(1)]
#[case::spare_places(CAP)]
fn a_cancelled_sent_call_no_longer_counts_against_the_pending_calls_bound(#[case] cap: usize) {
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { "max_pending_calls": 1 } });
    let (answered, read) = goodfetch_test_support::runtime().block_on(async {
        let (sent, heard) = tokio::sync::oneshot::channel();
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let mut cancelled = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 0 }))
                .into_future();
            std::future::poll_fn(|context| {
                assert!(cancelled.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;
            heard.await.unwrap();
            drop(cancelled);
            numbered(connection, 1).await
        });
        tokio::join!(client, serve(incoming, capped(cap), cap, Some(sent)))
    });

    let methods: Vec<&str> = read
        .requests
        .iter()
        .map(|(method, _)| method.as_str())
        .collect();
    assert_eq!(
        (answered.is_ok(), methods),
        (true, vec![PAGE_GOTO.name, CANCEL, ENGINE_INFO.name]),
        "{answered:?}"
    );
}

/// The engine streams past its credits while the reader is idle. The
/// Connection must cancel the failed stream and keep its place in flight
/// until the engine answers, even if the reader never polls again.
#[test]
fn a_stream_past_its_credits_is_cancelled_before_the_next_call_is_sent() {
    let (network, incoming) = scripted();
    let (answered, read) = goodfetch_test_support::runtime().block_on(async {
        let (granted, stop_reading) = tokio::sync::oneshot::channel();
        let client = on_connection(&network, hello(), async |connection| {
            let mut records = connection.stream::<Value>(
                "run.records",
                &json!({"run_id": "nightly", "dataset": "products"}),
                "$/record",
            );
            // Poll only until the peer sees the initial grant. Keep the
            // stream alive so its drop cannot send the expected cancel.
            tokio::select! {
                biased;
                ready = stop_reading => ready.unwrap(),
                item = records.next() => panic!("unexpected Record {item:?}"),
            }
            let answer = tokio::time::timeout(Duration::from_secs(1), numbered(connection, 1))
                .await
                .expect("the next call stayed queued after the stream answered");
            drop(records);
            answer
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &capped(1))).await.unwrap();
            let first = lines.next_line().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(&first).unwrap();
            let grant = lines.next_line().await.unwrap().unwrap();
            let credit: Value = serde_json::from_str(&grant).unwrap();
            assert_eq!(credit["method"], "$/credit");
            granted.send(()).unwrap();

            // Exceed the window and the extra place for the sent id.
            let credits = credit["params"]["credits"].as_u64().unwrap();
            for number in 1..=credits + 2 {
                let item = json!({
                    "jsonrpc": "2.0", "method": "$/record",
                    "params": {"id": request["id"], "record": {"number": number}}
                });
                writer
                    .write_all(format!("{item}\n").as_bytes())
                    .await
                    .unwrap();
            }
            let cancel = tokio::time::timeout(IDLE, lines.next_line())
                .await
                .expect("the Connection did not cancel the overflowing stream")
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&cancel).unwrap(),
                json!({"jsonrpc": "2.0", "method": CANCEL, "params": {"id": request["id"]}})
            );
            assert!(tokio::time::timeout(IDLE, lines.next_line()).await.is_err());
            writer.write_all(&reply(&first, &json!({}))).await.unwrap();
            serve_answered(lines, writer).await
        };
        tokio::join!(client, peer)
    });

    assert!(answered.is_ok(), "{answered:?}");
    assert_eq!(read, [Some(1)]);
}

/// Polls once without giving the Connection a turn.
async fn poll_once(call: &mut Reply<Value>) -> Poll<Result<Value, Error>> {
    std::future::poll_fn(|context| Poll::Ready(call.as_mut().poll(context))).await
}

/// The refusal was ready in the poll that submitted the call.
fn assert_overloaded(refusal: Poll<Result<Value, Error>>, bound: OverloadedBound, value: u64) {
    let Poll::Ready(Err(refused)) = refusal else {
        panic!("expected an immediate refusal, got {refusal:?}");
    };
    assert_eq!(refused.code(), ErrorCode::CONNECTION_OVERLOADED);
    assert_eq!(
        refused.details::<ConnectionOverloadedDetails>(),
        Some(ConnectionOverloadedDetails { bound, value })
    );
}

/// The current-thread runtime cannot drive the Connection between these
/// polls. The first call occupies the whole bound, even when its line is
/// larger than the byte bound and is admitted because nothing else waits.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[rstest::rstest]
#[case::calls("max_pending_calls", OverloadedBound::PendingCalls)]
#[case::bytes("max_queued_write_bytes", OverloadedBound::QueuedWriteBytes)]
fn a_call_past_its_bound_is_refused_before_the_connection_runs(
    #[case] setting: &str,
    #[case] bound: OverloadedBound,
) {
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { (setting): 1 } });
    let ((refusal, answered), read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let mut first = numbered(connection, 0);
            assert!(poll_once(&mut first).await.is_pending());
            let refusal = poll_once(&mut numbered(connection, 1)).await;
            (refusal, first.await)
        });
        tokio::join!(client, serve(incoming, capped(CAP), CAP, None))
    });

    assert_overloaded(refusal, bound, 1);
    assert!(answered.is_ok(), "{answered:?}");
    assert_eq!(read.requests, [(ENGINE_INFO.name.to_owned(), Some(0))]);
}

/// Dropping an unsent call frees both bounds before the Connection gets
/// a turn. Only its replacement reaches the peer, with no `$/cancel`.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`
#[test]
fn a_call_abandoned_before_the_connection_runs_releases_its_place_and_bytes() {
    let (network, incoming) = scripted();
    let settings = json!({
        "connection": { "max_pending_calls": 1, "max_queued_write_bytes": 1 }
    });
    let (answered, read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let mut abandoned = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 0 }))
                .into_future();
            assert!(poll_once(&mut abandoned).await.is_pending());
            drop(abandoned);
            numbered(connection, 1).await
        });
        tokio::join!(client, serve(incoming, capped(CAP), CAP, None))
    });

    assert!(answered.is_ok(), "{answered:?}");
    assert_eq!(read.requests, [(ENGINE_INFO.name.to_owned(), Some(1))]);
}

/// A sent call gives up its pending place at once. Its ordered cancel
/// occupies the byte bound even before the Connection takes it.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[test]
fn a_cancel_waiting_to_be_written_counts_towards_the_byte_bound() {
    let (network, incoming) = scripted();
    let settings = json!({
        "connection": { "max_pending_calls": 1, "max_queued_write_bytes": 1 }
    });
    let (refusal, read) = goodfetch_test_support::runtime().block_on(async {
        let (sent, heard) = tokio::sync::oneshot::channel();
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let mut first = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 0 }))
                .into_future();
            assert!(poll_once(&mut first).await.is_pending());
            heard.await.unwrap();
            drop(first);
            poll_once(&mut numbered(connection, 1)).await
        });
        tokio::join!(client, serve(incoming, capped(CAP), CAP, Some(sent)))
    });

    assert_overloaded(refusal, OverloadedBound::QueuedWriteBytes, 1);
    assert_eq!(
        read.requests,
        [
            (PAGE_GOTO.name.to_owned(), Some(0)),
            (CANCEL.to_owned(), None)
        ]
    );
}

/// The first reader queues `events.subscribe` with `run_id` (102 bytes),
/// its initial `$/credit` (69) and `session.on` for `session-1` (98),
/// including each newline. No task runs between joining and polling the
/// reader.
///
/// Covers: `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[rstest::rstest]
#[case::one_byte_short(268, Some(OverloadedBound::QueuedWriteBytes))]
#[case::exact_fit(269, None)]
fn the_byte_bound_counts_a_subscriptions_initial_credit_before_dispatch(
    #[case] bound: u64,
    #[case] expected: Option<OverloadedBound>,
) {
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { "max_queued_write_bytes": bound } });
    let (refusal, heard) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let mut pages = page.session().events(goodfetch_collie_client::events::Page);
            let refusal = tokio::select! {
                biased;
                item = pages.next() => {
                    let error = item.unwrap().unwrap_err();
                    assert_eq!(error.code(), ErrorCode::CONNECTION_OVERLOADED);
                    Some(error.details::<ConnectionOverloadedDetails>().unwrap().bound)
                }
                () = std::future::ready(()) => None,
            };
            drop(pages);
            run.close().await.unwrap();
            refusal
        });
        tokio::join!(client, crate::events::engine(incoming, |_| Vec::new()))
    });

    assert_eq!(refusal, expected);
    assert!(heard.iter().all(|message| message["method"] != "$/credit"));
}

/// Two complete request lines fit exactly. A second index with one
/// extra digit tips the pair over the bound before either can be sent.
///
/// Covers: `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[test]
fn the_byte_bound_counts_each_request_id_and_newline() {
    // The requests after hello both have single-digit IDs.
    let line = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": 2, "method": ENGINE_INFO.name, "params": {"index": 0}
    }))
    .unwrap();
    let bound = 2 * (line.len() + 1);
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { "max_queued_write_bytes": bound } });
    let (answered, read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let mut first = numbered(connection, 0);
            assert!(poll_once(&mut first).await.is_pending());
            let refusal = poll_once(&mut numbered(connection, 10)).await;
            assert_overloaded(
                refusal,
                OverloadedBound::QueuedWriteBytes,
                u64::try_from(bound).unwrap(),
            );
            all(vec![first, numbered(connection, 1)]).await
        });
        tokio::join!(client, serve(incoming, capped(CAP), CAP, None))
    });

    assert!(answered.iter().all(Result::is_ok), "{answered:?}");
    let indexes: Vec<_> = read.requests.iter().map(|(_, index)| *index).collect();
    assert_eq!(indexes, [Some(0), Some(1)]);
}

/// The first line is larger than the in-memory link. Abandoning it
/// frees its caller's place, but the writer still owes the whole line.
/// A fresh call fits once the peer drains the line, even with no answer.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[test]
fn abandoning_a_partly_written_call_frees_its_place_but_keeps_its_bytes() {
    use tokio::io::AsyncBufReadExt as _;

    let (network, incoming) = scripted();
    let settings = json!({
        "connection": { "max_pending_calls": 1, "max_queued_write_bytes": 64 * 1024 }
    });
    goodfetch_test_support::runtime().block_on(async {
        let (opened, (mut lines, writer)) = tokio::join!(
            ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello_with(settings),
            ),
            async {
                let (mut lines, mut writer) = incoming.accept().await;
                let hello = lines.next_line().await.unwrap().unwrap();
                writer.write_all(&reply(&hello, &capped(2))).await.unwrap();
                (lines, writer)
            },
        );
        let (connection, _) = opened.unwrap();
        let mut large = connection
            .call::<Value>(
                ENGINE_INFO.name,
                &json!({ "index": 0, "large": "x".repeat(100 * 1024) }),
            )
            .into_future();
        assert!(poll_once(&mut large).await.is_pending());
        // A prefix reached the peer. Even though less than 64 KiB remains,
        // this request is still in the middle of a write.
        assert_ne!(lines.get_mut().fill_buf().await.unwrap(), b"");
        drop(large);
        let refusal = poll_once(&mut numbered(&connection, 1)).await;
        assert_overloaded(refusal, OverloadedBound::QueuedWriteBytes, 64 * 1024);

        let line = lines.next_line().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["params"]["index"], 0);
        let (answered, read) = tokio::join!(
            async {
                let answered = numbered(&connection, 2).await;
                connection.close().await.unwrap();
                answered
            },
            serve_answered(lines, writer),
        );
        assert!(answered.is_ok(), "{answered:?}");
        assert_eq!(read, [Some(2)]);
    });
}

/// Past `connection.max_pending_calls`, set in the Connection's own
/// settings, the next call fails at once with `connection_overloaded`,
/// the bound `pending_calls` and its value, unsent, while the calls made
/// before it go on (AC 3).
///
/// Covers: `setting:connection.max_pending_calls`, `error:connection_overloaded`
#[test]
fn a_call_past_the_pending_calls_bound_fails_at_once_overloaded() {
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { "max_pending_calls": 2 } });
    let (outcomes, read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello_with(settings), async |connection| {
            all((0..3).map(|index| numbered(connection, index)).collect()).await
        });
        tokio::join!(client, serve(incoming, capped(CAP), CAP, None))
    });

    let Err(refused) = &outcomes[2] else {
        panic!("{outcomes:?}");
    };
    assert_eq!(
        (
            refused.code(),
            refused.details::<ConnectionOverloadedDetails>(),
            outcomes[0].is_ok() && outcomes[1].is_ok(),
            read.requests.len(),
        ),
        (
            ErrorCode::CONNECTION_OVERLOADED,
            Some(ConnectionOverloadedDetails {
                bound: OverloadedBound::PendingCalls,
                value: 2,
            }),
            true,
            2,
        )
    );
}

/// While bytes wait to be written, a call whose message would pass
/// `connection.max_queued_write_bytes` fails at once with
/// `connection_overloaded` and the bound `queued_write_bytes`, while one
/// message larger than the bound is still taken when nothing waits.
///
/// Covers: `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[test]
fn a_call_past_the_queued_write_bytes_bound_fails_at_once_overloaded() {
    // The in-memory link holds 64 KiB the engine has not read, so the
    // larger call waits to be written while the engine reads nothing.
    let (network, incoming) = scripted();
    let settings = json!({ "connection": { "max_queued_write_bytes": 64 * 1024 } });
    let large = "x".repeat(100 * 1024);
    let (outcomes, read) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello_with(settings), async |connection| {
            let large = connection
                .call::<Value>(ENGINE_INFO.name, &json!({ "index": 0, "large": large }))
                .into_future();
            all(vec![large, numbered(connection, 1)]).await
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            // Reads nothing until the Client has done all it can.
            tokio::time::sleep(IDLE).await;
            serve_answered(lines, writer).await
        };
        tokio::join!(client, peer)
    });

    let Err(refused) = &outcomes[1] else {
        panic!("{outcomes:?}");
    };
    assert_eq!(
        (
            refused.code(),
            refused.details::<ConnectionOverloadedDetails>(),
            outcomes[0].is_ok(),
            read,
        ),
        (
            ErrorCode::CONNECTION_OVERLOADED,
            Some(ConnectionOverloadedDetails {
                bound: OverloadedBound::QueuedWriteBytes,
                value: 64 * 1024,
            }),
            true,
            vec![Some(0)],
        )
    );
}

/// Answers each request at once until the Client closes: the `index` of
/// each, in the order read.
async fn serve_answered(mut lines: PeerLines, mut writer: PeerWriter) -> Vec<Option<u64>> {
    let mut read = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        let request: Value = serde_json::from_str(&line).unwrap();
        read.push(request["params"]["index"].as_u64());
        writer.write_all(&reply(&line, &json!({}))).await.unwrap();
    }
    writer.shutdown().await.unwrap();
    read
}

/// A bound of the Connection's own that is no whole number of 1 or more
/// refuses the opening with `setting_invalid`, its key and the run layer,
/// before the engine is reached.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `error:setting_invalid`
#[rstest::rstest]
#[case::no_call_at_all("max_pending_calls", json!(0))]
#[case::a_fraction_of_a_byte("max_queued_write_bytes", json!(1.5))]
#[case::no_number("max_pending_calls", json!("ten"))]
fn a_bound_that_is_no_whole_number_from_one_refuses_the_opening(
    #[case] bound: &str,
    #[case] value: Value,
) {
    let (network, _incoming) = scripted();
    let opened = goodfetch_test_support::runtime().block_on(async {
        ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &network,
            &Endpoint::InMemory,
            hello_with(json!({ "connection": { bound: value } })),
        )
        .await
    });

    let Err(refused) = opened else {
        panic!("the opening was not refused");
    };
    let details: SettingInvalidDetails = refused.details().unwrap();
    assert_eq!(
        (refused.code(), details.key, details.layer),
        (
            ErrorCode::SETTING_INVALID,
            format!("connection.{bound}"),
            Some(SettingsLayer::Run),
        )
    );
}

/// What `hello` answers when it keeps `cap` calls in flight and resolves
/// `timeouts`.
fn capped_with_timeouts(cap: usize, timeouts: Value) -> Value {
    let mut said = capped(cap);
    said["timeouts"] = timeouts;
    said
}

/// A typed call with no explicit `.timeout(...)` takes its resolved
/// `hello.timeouts` limit while queued, preserving `layer` and `origin`,
/// while an explicit `.no_timeout()` (or a setting absent from `hello.timeouts`)
/// waits unbounded in the queue.
///
/// Covers: `error:deadline_exceeded`
#[test]
fn a_queued_call_uses_hello_timeouts_and_preserves_layer_and_origin() {
    let (network, incoming) = scripted();
    let timeouts = json!([
        {
            "key": "timeout.navigation",
            "value": 50,
            "layer": "user_configuration",
        },
        {
            "key": "timeout.action",
            "value": null,
            "layer": "project_configuration",
        }
    ]);
    let ((timed_out_err, unbounded_ok, no_timeout_ok), read) = goodfetch_test_support::runtime()
        .block_on(async {
            let client = on_connection(&network, hello(), async |connection| {
                let first = numbered(connection, 0);
                // Uses resolved `timeout.navigation` (50 ms, layer = UserConfiguration, origin = None).
                let resolved_nav = connection
                    .call::<Value>(PAGE_GOTO.name, &json!({ "index": 1 }))
                    .wire_timeout("timeout.navigation")
                    .into_future();
                // `timeout.action` is `null` in `hello.timeouts` -> unbounded locally.
                let null_setting = connection
                    .call::<Value>("page.click", &json!({ "index": 2 }))
                    .wire_timeout("timeout.action")
                    .into_future();
                // Explicit `.no_timeout()` -> unbounded even though `timeout.navigation` is 50 ms.
                let explicit_off = connection
                    .call::<Value>(PAGE_GOTO.name, &json!({ "index": 3 }))
                    .wire_timeout("timeout.navigation")
                    .no_timeout()
                    .into_future();
                let outcomes = all(vec![first, resolved_nav, null_setting, explicit_off]).await;
                let mut iter = outcomes.into_iter();
                assert!(iter.next().unwrap().is_ok());
                (
                    iter.next().unwrap().unwrap_err(),
                    iter.next().unwrap().is_ok(),
                    iter.next().unwrap().is_ok(),
                )
            });
            let peer = async {
                let (mut lines, mut writer) = incoming.accept().await;
                let hello = lines.next_line().await.unwrap().unwrap();
                writer
                    .write_all(&reply(&hello, &capped_with_timeouts(1, timeouts)))
                    .await
                    .unwrap();
                let first = lines.next_line().await.unwrap().unwrap();
                // Hold the single slot past 50 ms so `resolved_nav` expires unsent.
                tokio::time::sleep(Duration::from_millis(80)).await;
                writer.write_all(&reply(&first, &json!({}))).await.unwrap();
                let request: Value = serde_json::from_str(&first).unwrap();
                let mut read = vec![request["params"]["index"].as_u64()];
                read.extend(serve_answered(lines, writer).await);
                read
            };
            tokio::join!(client, peer)
        });

    let details: DeadlineExceededDetails = timed_out_err.details().unwrap();
    assert_eq!(
        (
            timed_out_err.code(),
            details.waited_for,
            details.limit.key.as_str(),
            details.limit.value,
            details.limit.layer,
            details.limit.origin,
            unbounded_ok,
            no_timeout_ok,
            read,
        ),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            WaitedFor::CALLS_IN_FLIGHT,
            "timeout.navigation",
            json!(50),
            SettingsLayer::UserConfiguration,
            None,
            true,
            true,
            vec![Some(0), Some(2), Some(3)],
        )
    );
    assert!(details.elapsed >= 50, "elapsed={}", details.elapsed);
}

/// Explicit `.timeout(...)` subtracts elapsed queue wait on first dispatch
/// (e.g. `1000 ms` queued `400 ms` -> `600 ms`, floored at `1 ms`), keeps
/// `max_queued_write_bytes` accounting exact when rewriting shrinks the frame,
/// and leaves resolved `hello.timeouts` defaults untouched on the wire.
#[test]
fn a_queued_call_with_explicit_timeout_subtracts_queue_wait_and_floors_at_one_ms() {
    let (network, incoming) = scripted();
    let timeouts = json!([{
        "key": "timeout.navigation",
        "value": 1000,
        "layer": "default",
    }]);
    let (outcomes, sent_params) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            let blocker = numbered(connection, 0);
            // Queued 400 ms -> dispatches with `"timeout": 600`.
            let subtracted = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 1 }))
                .wire_timeout("timeout.navigation")
                .timeout(Duration::from_millis(1000))
                .into_future();
            // Queued 999.5 ms (400 + 599.5) of 1000 ms -> floored at `"timeout": 1`.
            let floored = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 2 }))
                .wire_timeout("timeout.navigation")
                .timeout(Duration::from_millis(1000))
                .into_future();
            // Resolved default (`timeout.navigation = 1000 ms`) queued 400 ms ->
            // must NOT inject `"timeout"` into wire params.
            let resolved_default = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 3 }))
                .wire_timeout("timeout.navigation")
                .into_future();
            all(vec![blocker, subtracted, resolved_default, floored]).await
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&hello, &capped_with_timeouts(1, timeouts)))
                .await
                .unwrap();

            let first = lines.next_line().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            writer.write_all(&reply(&first, &json!({}))).await.unwrap();

            let second = lines.next_line().await.unwrap().unwrap();
            let second_req: Value = serde_json::from_str(&second).unwrap();
            writer.write_all(&reply(&second, &json!({}))).await.unwrap();

            let third = lines.next_line().await.unwrap().unwrap();
            let third_req: Value = serde_json::from_str(&third).unwrap();
            // Hold third until 999 ms total wait (400 + 599) -> 1 ms remaining -> `"timeout": 1`.
            tokio::time::sleep(Duration::from_millis(599)).await;
            writer.write_all(&reply(&third, &json!({}))).await.unwrap();

            let fourth = lines.next_line().await.unwrap().unwrap();
            let fourth_req: Value = serde_json::from_str(&fourth).unwrap();
            writer.write_all(&reply(&fourth, &json!({}))).await.unwrap();

            writer.shutdown().await.unwrap();
            (
                second_req["params"].clone(),
                third_req["params"].clone(),
                fourth_req["params"].clone(),
            )
        };
        tokio::join!(client, peer)
    });

    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    let (subtracted_params, resolved_params, floored_params) = sent_params;
    assert_eq!(subtracted_params["index"], json!(1));
    assert_eq!(subtracted_params["timeout"], json!(600));
    assert_eq!(resolved_params["index"], json!(3));
    assert!(
        resolved_params.get("timeout").is_none(),
        "resolved default must not inject wire timeout: {resolved_params}"
    );
    assert_eq!(floored_params["index"], json!(2));
    assert_eq!(floored_params["timeout"], json!(1));
}

/// `RawCall` honors explicit positive integer `params["timeout"]` while queued
/// (subtracting wait on dispatch and failing unsent past it) while passing `0`,
/// negative, float, string, `null`, and `.timeout(Duration::ZERO)` untouched
/// to the engine.
#[test]
fn raw_call_honors_explicit_params_timeout_and_passes_zero_or_invalid_to_engine() {
    let (network, incoming) = scripted();
    let (outcomes, sent_requests) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            let blocker = numbered(connection, 0);
            let subtracted = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 1, "timeout": 1000 }))
                .into_future();
            let expired = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 2, "timeout": 50 }))
                .into_future();
            let zero_param = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 3, "timeout": 0 }))
                .into_future();
            let neg_param = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 4, "timeout": -5 }))
                .into_future();
            let float_param = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 5, "timeout": 1.5 }))
                .into_future();
            let str_param = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 6, "timeout": "100" }))
                .into_future();
            let null_param = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 7, "timeout": null }))
                .into_future();
            let zero_opt = connection
                .raw_call(PAGE_GOTO.name)
                .params(json!({ "index": 8 }))
                .timeout(Duration::ZERO)
                .into_future();
            all(vec![
                blocker,
                subtracted,
                expired,
                zero_param,
                neg_param,
                float_param,
                str_param,
                null_param,
                zero_opt,
            ])
            .await
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &capped(1))).await.unwrap();

            let first = lines.next_line().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            writer.write_all(&reply(&first, &json!({}))).await.unwrap();

            let mut received = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                received.push((
                    req["params"]["index"].as_u64(),
                    req["params"]["timeout"].clone(),
                ));
                writer.write_all(&reply(&line, &json!({}))).await.unwrap();
            }
            writer.shutdown().await.unwrap();
            received
        };
        tokio::join!(client, peer)
    });

    assert!(outcomes[0].is_ok());
    assert!(outcomes[1].is_ok());
    let expired_err = outcomes[2].as_ref().unwrap_err();
    let details: DeadlineExceededDetails = expired_err.details().unwrap();
    assert_eq!(
        (
            expired_err.code(),
            details.waited_for,
            details.limit.key.as_str(),
            details.limit.value,
            details.limit.layer,
            details.limit.origin,
        ),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            WaitedFor::CALLS_IN_FLIGHT,
            "timeout",
            json!(50),
            SettingsLayer::Run,
            Some(RunOrigin::Argument),
        )
    );
    for outcome in &outcomes[3..] {
        assert!(outcome.is_ok(), "{outcome:?}");
    }
    assert_eq!(
        sent_requests,
        vec![
            (Some(1), json!(600)),
            (Some(3), json!(0)),
            (Some(4), json!(-5)),
            (Some(5), json!(1.5)),
            (Some(6), json!("100")),
            (Some(7), json!(null)),
            (Some(8), json!(0)),
        ]
    );
}

/// All 4 Run-lifetime openers (`run.start`, `recipe.start`,
/// `catalog_run.start`, `crawl.start`) keep their `timeout` as a Run lifetime
/// (never expiring behind `timeout.run` and never subtracting queue wait),
/// whereas `run.finish` honors `timeout.run` as a call-wait deadline.
#[test]
fn run_lifetime_openers_are_never_bounded_by_timeout_run_while_run_finish_is() {
    let (network, incoming) = scripted();
    let timeouts = json!([{
        "key": "timeout.run",
        "value": 50,
        "layer": "project_configuration",
    }]);
    let ((openers_ok, finish_err), sent_openers) =
        goodfetch_test_support::runtime().block_on(async {
            let client = on_connection(&network, hello(), async |connection| {
                let blocker = numbered(connection, 0);
                let run_start_param = connection
                    .raw_call("run.start")
                    .params(json!({ "timeout": 5000 }))
                    .into_future();
                let recipe_start_opt = connection
                    .raw_call("recipe.start")
                    .timeout(Duration::from_secs(5))
                    .into_future();
                let catalog_run_start = connection
                    .raw_call("catalog_run.start")
                    .params(json!({ "timeout": 5000 }))
                    .into_future();
                let crawl_start_off = connection
                    .raw_call("crawl.start")
                    .no_timeout()
                    .into_future();
                let run_finish = connection
                    .call::<Value>("run.finish", &json!({ "run_id": "run-1" }))
                    .wire_timeout("timeout.run")
                    .into_future();
                let mut outcomes = all(vec![
                    blocker,
                    run_start_param,
                    recipe_start_opt,
                    catalog_run_start,
                    crawl_start_off,
                    run_finish,
                ])
                .await;
                let finish_err = outcomes.pop().unwrap().unwrap_err();
                (outcomes.iter().all(Result::is_ok), finish_err)
            });
            let peer = async {
                let (mut lines, mut writer) = incoming.accept().await;
                let hello = lines.next_line().await.unwrap().unwrap();
                writer
                    .write_all(&reply(&hello, &capped_with_timeouts(1, timeouts)))
                    .await
                    .unwrap();

                let first = lines.next_line().await.unwrap().unwrap();
                // Hold slot past `timeout.run` (50 ms).
                tokio::time::sleep(Duration::from_millis(80)).await;
                writer.write_all(&reply(&first, &json!({}))).await.unwrap();

                let mut seen = Vec::new();
                while let Some(line) = lines.next_line().await.unwrap() {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    seen.push((
                        req["method"].as_str().unwrap().to_owned(),
                        req["params"]["timeout"].clone(),
                    ));
                    writer.write_all(&reply(&line, &json!({}))).await.unwrap();
                }
                writer.shutdown().await.unwrap();
                seen
            };
            tokio::join!(client, peer)
        });

    assert!(openers_ok);
    let details: DeadlineExceededDetails = finish_err.details().unwrap();
    assert_eq!(
        (
            finish_err.code(),
            details.waited_for,
            details.limit.key.as_str(),
            details.limit.value,
            details.limit.layer,
            details.limit.origin,
        ),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            WaitedFor::CALLS_IN_FLIGHT,
            "timeout.run",
            json!(50),
            SettingsLayer::ProjectConfiguration,
            None,
        )
    );
    assert_eq!(
        sent_openers,
        vec![
            ("run.start".to_owned(), json!(5000)),
            ("recipe.start".to_owned(), json!(5000)),
            ("catalog_run.start".to_owned(), json!(5000)),
            ("crawl.start".to_owned(), json!(null)),
        ]
    );
}

/// An in-memory dialer whose every dial hands the engine end of a new link to
/// the test, enabling deterministic reconnect scenarios.
struct RelinkDial(mpsc::UnboundedSender<DuplexStream>);

impl Dial for RelinkDial {
    fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
        let (client, engine) = tokio::io::duplex(64 * 1024);
        let dialed = self.0.send(engine).map_err(io::Error::other);
        Box::pin(async move {
            dialed?;
            let (reader, writer) = tokio::io::split(client);
            Ok(Link::new(reader, writer))
        })
    }
}

fn exposed_endpoint() -> Endpoint {
    Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 7878,
        authority: "127.0.0.1:7878".to_owned(),
        tls: false,
        ca_file: None,
    })
}

fn split_stream(stream: DuplexStream) -> (PeerLines, PeerWriter) {
    let (read, write) = tokio::io::split(stream);
    (BufReader::new(read).lines(), write)
}

/// Reconnect resends preserve the exact first-dispatched reduced wire timeout
/// (`600 ms`, even across repeated link drops), reset cap to uncapped when the
/// new `hello` omits `max_calls_in_flight`, enforce a lowered cap when `hello`
/// changes it, and fail non-replayable Effects with `connection_lost`.
#[test]
fn reconnect_resend_preserves_reduced_timeout_resets_cap_and_drops_effects() {
    goodfetch_test_support::runtime().block_on(async {
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (links_tx, mut links_rx) = mpsc::unbounded_channel();
        let network = Network::in_memory(RelinkDial(links_tx));
        let endpoint = exposed_endpoint();

        let (connection, (mut lines1, mut writer1)) = tokio::join!(
            async {
                ClientConnection::open_within(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &network,
                    &endpoint,
                    hello(),
                    ConnectTimeout::off(),
                    ListenerQueue::default(),
                    None,
                    None,
                )
                .await
                .unwrap()
                .0
            },
            async {
                let (mut lines, mut writer) = split_stream(links_rx.recv().await.unwrap());
                let greeting = lines.next_line().await.unwrap().unwrap();
                writer
                    .write_all(&reply(&greeting, &capped(1)))
                    .await
                    .unwrap();
                (lines, writer)
            }
        );

        let blocker = numbered(&connection, 0);
        let mut replayable = connection
            .raw_call("run.list")
            .params(json!({ "index": 1 }))
            .timeout(Duration::from_millis(1000))
            .into_future();

        let (first_timeout, second_timeout, third_timeout, effect_err, third_res) = tokio::join!(
            async {
                let (blocker_res, replay_res) = tokio::join!(blocker, &mut replayable);
                assert!(blocker_res.is_ok());
                replay_res.unwrap()
            },
            async {
                let first = lines1.next_line().await.unwrap().unwrap();
                tokio::time::sleep(Duration::from_millis(400)).await;
                writer1.write_all(&reply(&first, &json!({}))).await.unwrap();

                // First dispatch on link 1: `1000 - 400 = 600`.
                let sent1 = lines1.next_line().await.unwrap().unwrap();
                let req1: Value = serde_json::from_str(&sent1).unwrap();
                let t1 = req1["params"]["timeout"].clone();

                // Drop link 1 before answering `replayable`.
                drop((lines1, writer1));

                // Link 2: omit `max_calls_in_flight` -> resets stale cap 1 to uncapped.
                let (mut lines2, mut writer2) = split_stream(links_rx.recv().await.unwrap());
                let greeting2 = lines2.next_line().await.unwrap().unwrap();
                writer2
                    .write_all(&reply(&greeting2, &said()))
                    .await
                    .unwrap();

                let resent2 = lines2.next_line().await.unwrap().unwrap();
                let req2: Value = serde_json::from_str(&resent2).unwrap();
                let t2 = req2["params"]["timeout"].clone();

                // While `replayable` is still in flight on uncapped link 2, submit two
                // more calls (a non-replayable Effect + another read) and verify both
                // dispatch immediately without waiting!
                let mut effect = connection
                    .call::<Value>("run.new_page", &json!({ "run_id": "run-1" }))
                    .into_future();
                let mut second_read = connection
                    .raw_call("run.list")
                    .params(json!({ "index": 2 }))
                    .into_future();
                assert!(poll_once(&mut effect).await.is_pending());
                assert!(poll_once(&mut second_read).await.is_pending());

                let l2_a = lines2.next_line().await.unwrap().unwrap();
                let l2_b = lines2.next_line().await.unwrap().unwrap();
                let m2: Vec<String> = [&l2_a, &l2_b]
                    .into_iter()
                    .map(|l| {
                        serde_json::from_str::<Value>(l).unwrap()["method"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect();
                assert_eq!(m2, vec!["run.new_page", "run.list"]);

                // Drop link 2 -> Effect must fail with `connection_lost` and never resend;
                // Link 3 lowers cap back to 1 and `replayable` STILL resends `"timeout": 600`.
                drop((lines2, writer2));
                let effect_err = effect.await.unwrap_err();

                let (mut lines3, mut writer3) = split_stream(links_rx.recv().await.unwrap());
                let greeting3 = lines3.next_line().await.unwrap().unwrap();
                writer3
                    .write_all(&reply(&greeting3, &capped(1)))
                    .await
                    .unwrap();

                let resent3 = lines3.next_line().await.unwrap().unwrap();
                let req3: Value = serde_json::from_str(&resent3).unwrap();
                let t3 = req3["params"]["timeout"].clone();
                assert_eq!(req3["params"]["index"], json!(1));
                // Cap 1 is enforced on link 3: `second_read` does not dispatch until
                // `replayable` is answered.
                assert!(
                    tokio::time::timeout(IDLE, lines3.next_line())
                        .await
                        .is_err()
                );
                writer3
                    .write_all(&reply(&resent3, &json!({ "runs": [] })))
                    .await
                    .unwrap();

                let second_resent = lines3.next_line().await.unwrap().unwrap();
                let second_req: Value = serde_json::from_str(&second_resent).unwrap();
                assert_eq!(second_req["method"], "run.list");
                assert_eq!(second_req["params"]["index"], json!(2));
                writer3
                    .write_all(&reply(&second_resent, &json!({ "runs": [] })))
                    .await
                    .unwrap();
                let second_reply = second_read.await.unwrap();
                writer3.shutdown().await.unwrap();

                (t1, t2, t3, effect_err, second_reply)
            }
        )
        .1;

        assert_eq!(
            (first_timeout, second_timeout, third_timeout),
            (json!(600), json!(600), json!(600))
        );
        assert_eq!(effect_err.code(), ErrorCode::CONNECTION_LOST);
        assert_eq!(third_res, json!({ "runs": [] }));
        connection.close().await.unwrap();
    });
}

/// On reconnect, a sent call whose deadline came from `hello.timeouts`
/// (`own == false`) starts a fresh hold timer from the link drop rather than
/// reusing its pre-drop timestamp, and preserves its `SettingLimit` layer and
/// origin if `hello` still takes past that fresh wait.
#[test]
fn reconnect_rearms_resolved_default_timeout_freshly_on_drop() {
    goodfetch_test_support::runtime().block_on(async {
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (links_tx, mut links_rx) = mpsc::unbounded_channel();
        let network = Network::in_memory(RelinkDial(links_tx));
        let endpoint = exposed_endpoint();
        let timeouts = json!([{
            "key": "timeout.run",
            "value": 500,
            "layer": "user_configuration",
        }]);

        let (connection, (mut lines1, writer1)) = tokio::join!(
            async {
                ClientConnection::open_within(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &network,
                    &endpoint,
                    hello(),
                    ConnectTimeout::off(),
                    ListenerQueue::default(),
                    None,
                    None,
                )
                .await
                .unwrap()
                .0
            },
            async {
                let (mut lines, mut writer) = split_stream(links_rx.recv().await.unwrap());
                let greeting = lines.next_line().await.unwrap().unwrap();
                writer
                    .write_all(&reply(
                        &greeting,
                        &capped_with_timeouts(1, timeouts.clone()),
                    ))
                    .await
                    .unwrap();
                (lines, writer)
            }
        );

        // Call 1 uses resolved `timeout.run` (500 ms), stays in flight 400 ms, then
        // link drops and link 2 greets after 250 ms backoff + 100 ms = 350 ms
        // (750 ms total > 500 ms, but fresh hold wait is 350 ms < 500 ms) -> survives!
        let call1 = connection
            .call::<Value>("run.list", &json!({ "index": 1 }))
            .wire_timeout("timeout.run");
        let (res1, (mut lines2, writer2)) = tokio::join!(call1, async {
            let first_frame = lines1.next_line().await.unwrap().unwrap();
            assert!(
                serde_json::from_str::<Value>(&first_frame).unwrap()["params"]
                    .get("timeout")
                    .is_none()
            );
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop((lines1, writer1));

            let (mut lines2, mut writer2) = split_stream(links_rx.recv().await.unwrap());
            let greeting2 = lines2.next_line().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            writer2
                .write_all(&reply(
                    &greeting2,
                    &capped_with_timeouts(1, timeouts.clone()),
                ))
                .await
                .unwrap();
            let resent = lines2.next_line().await.unwrap().unwrap();
            writer2
                .write_all(&reply(&resent, &json!({ "runs": [] })))
                .await
                .unwrap();
            (lines2, writer2)
        });
        assert_eq!(res1.unwrap(), json!({ "runs": [] }));

        // Call 2 uses resolved `timeout.run` (500 ms), drops, and link 3 delays
        // `hello` past the fresh 500 ms hold wait -> expires with `waited_for: hello`
        // preserving `UserConfiguration` layer.
        let call2 = connection
            .call::<Value>("run.list", &json!({ "index": 2 }))
            .wire_timeout("timeout.run");
        let (err2, _hold3) = tokio::join!(call2, async {
            let _line = lines2.next_line().await.unwrap().unwrap();
            drop((lines2, writer2));
            let (mut lines3, writer3) = split_stream(links_rx.recv().await.unwrap());
            let _greeting3 = lines3.next_line().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
            (lines3, writer3)
        });
        let failure = err2.unwrap_err();
        let details: DeadlineExceededDetails = failure.details().unwrap();
        assert_eq!(
            (
                failure.code(),
                details.waited_for,
                details.limit.key.as_str(),
                details.limit.value,
                details.limit.layer,
                details.limit.origin,
            ),
            (
                ErrorCode::DEADLINE_EXCEEDED,
                WaitedFor::HELLO,
                "timeout.run",
                json!(500),
                SettingsLayer::UserConfiguration,
                None,
            )
        );
        connection.close().await.unwrap();
    });
}

/// An engine `too_many_calls` refusal is surfaced directly without automatic
/// retry and remains distinct from local `connection_overloaded`.
#[test]
fn too_many_calls_is_returned_without_retry_and_distinct_from_connection_overloaded() {
    let (network, incoming) = scripted();
    let (outcome, seen) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            numbered(connection, 7).await
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&greeting, &said())).await.unwrap();
            let mut count = 0_usize;
            while let Some(line) = lines.next_line().await.unwrap() {
                count += 1;
                writer.write_all(&too_many(&line)).await.unwrap();
            }
            writer.shutdown().await.unwrap();
            count
        };
        tokio::join!(client, peer)
    });

    let err = outcome.unwrap_err();
    assert_eq!(err.code(), ErrorCode::TOO_MANY_CALLS);
    assert_ne!(err.code(), ErrorCode::CONNECTION_OVERLOADED);
    assert!(err.retryable());
    assert_eq!(
        seen, 1,
        "too_many_calls must never be retried automatically"
    );
}

/// An `engine_panicked` error fails its call non-retryably and frees its
/// in-flight slot (including after the caller already dropped/cancelled the
/// future), allowing the next queued call to dispatch cleanly.
#[test]
fn cancel_and_engine_panicked_race_frees_cap_slot_without_retry() {
    let panicked = |line: &str| -> Vec<u8> {
        let request: Value = serde_json::from_str(line).unwrap();
        let mut answer = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "error": {
                "code": ENGINE_PANICKED.group.json_rpc_class(),
                "message": "engine task panicked",
                "data": { "code": ENGINE_PANICKED.name, "retryable": ENGINE_PANICKED.retryable },
            },
        }))
        .unwrap();
        answer.push(b'\n');
        answer
    };

    let (network, incoming) = scripted();
    let ((err1, res2, res4), read_methods) = goodfetch_test_support::runtime().block_on(async {
        let client = on_connection(&network, hello(), async |connection| {
            // Part 1: in-flight call receives `engine_panicked`, freeing cap for call 2.
            let c1 = numbered(connection, 1);
            let c2 = numbered(connection, 2);
            let mut first_pair = all(vec![c1, c2]).await;
            let res2 = first_pair.pop().unwrap();
            let err1 = first_pair.pop().unwrap().unwrap_err();

            // Part 2: cancelled in-flight call holds cap until engine replies `engine_panicked`.
            let mut c3 = connection
                .call::<Value>(PAGE_GOTO.name, &json!({ "index": 3 }))
                .into_future();
            let mut c4 = numbered(connection, 4);
            assert!(poll_once(&mut c3).await.is_pending());
            assert!(poll_once(&mut c4).await.is_pending());
            // Let c3 reach the peer, then cancel c3 before peer replies.
            tokio::time::sleep(IDLE).await;
            drop(c3);
            let res4 = c4.await;
            (err1, res2, res4)
        });
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&greeting, &capped(1)))
                .await
                .unwrap();

            let mut methods = Vec::new();
            let l1 = lines.next_line().await.unwrap().unwrap();
            methods.push(
                serde_json::from_str::<Value>(&l1).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            writer.write_all(&panicked(&l1)).await.unwrap();

            let l2 = lines.next_line().await.unwrap().unwrap();
            methods.push(
                serde_json::from_str::<Value>(&l2).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            writer.write_all(&reply(&l2, &json!({}))).await.unwrap();

            let l3 = lines.next_line().await.unwrap().unwrap();
            methods.push(
                serde_json::from_str::<Value>(&l3).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            let cancel = lines.next_line().await.unwrap().unwrap();
            methods.push(
                serde_json::from_str::<Value>(&cancel).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            // Slot stays held until engine answers the cancelled call.
            assert!(tokio::time::timeout(IDLE, lines.next_line()).await.is_err());
            writer.write_all(&panicked(&l3)).await.unwrap();

            let l4 = lines.next_line().await.unwrap().unwrap();
            methods.push(
                serde_json::from_str::<Value>(&l4).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            writer.write_all(&reply(&l4, &json!({}))).await.unwrap();

            writer.shutdown().await.unwrap();
            methods
        };
        tokio::join!(client, peer)
    });

    assert_eq!(err1.code(), ErrorCode::ENGINE_PANICKED);
    assert!(!err1.retryable());
    assert!(res2.is_ok(), "{res2:?}");
    assert!(res4.is_ok(), "{res4:?}");
    assert_eq!(
        read_methods,
        vec![
            ENGINE_INFO.name,
            ENGINE_INFO.name,
            PAGE_GOTO.name,
            CANCEL,
            ENGINE_INFO.name,
        ]
    );
}

/// Pure-std `Wake` + `thread::park` executor with zero Tokio context on the
/// calling thread (ADR 0081).
struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on_non_tokio<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

/// Calls with queued deadlines and resolved `hello.timeouts` must run cleanly
/// from a pure-std non-Tokio executor without panicking (ADR 0081).
#[test]
fn queued_deadlines_work_from_a_pure_std_non_tokio_executor() {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "test thread must not have an entered Tokio runtime"
    );

    let (network, incoming) = scripted();
    let one = std::num::NonZeroUsize::MIN;
    let peer_rt = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let client_rt = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();

    let timeouts = json!([{
        "key": "timeout.navigation",
        "value": 30,
        "layer": "default",
    }]);
    let (first_seen_tx, first_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
    let peer_tasks = tokio_util::task::TaskTracker::new();
    let peer_handle = peer_tasks.spawn_on(
        async move {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&greeting, &capped_with_timeouts(1, timeouts)))
                .await
                .unwrap();
            let first = lines.next_line().await.unwrap().unwrap();
            first_seen_tx.send(()).unwrap();
            // Hold the sole place until the queued call expires unsent.
            release_first_rx.await.unwrap();
            writer.write_all(&reply(&first, &json!({}))).await.unwrap();
            serve_answered(lines, writer).await
        },
        peer_rt.handle(),
    );
    peer_tasks.close();

    let err = block_on_non_tokio(async {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::owned(client_rt),
            &network,
            &Endpoint::InMemory,
            hello(),
        )
        .await
        .unwrap();
        let mut blocker = numbered(&connection, 0);
        // Poll `blocker` once so it is submitted and holds the sole place.
        std::future::poll_fn(|context| {
            assert!(blocker.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        first_seen_rx.await.unwrap();
        let timed = connection
            .call::<Value>(PAGE_GOTO.name, &json!({ "index": 1 }))
            .wire_timeout("timeout.navigation")
            .into_future();
        let err = timed.await.unwrap_err().clone_for_assert();
        release_first_tx.send(()).unwrap();
        assert!(blocker.await.is_ok());
        connection.close().await.unwrap();
        err
    });

    let remaining = peer_rt.block_on(peer_handle).unwrap();
    assert_eq!(remaining, Vec::<Option<u64>>::new());
    let (code, details) = err;
    assert_eq!(code, ErrorCode::DEADLINE_EXCEEDED);
    assert_eq!(details.waited_for, WaitedFor::CALLS_IN_FLIGHT);
    assert_eq!(details.limit.key, "timeout.navigation");
    assert_eq!(details.limit.value, json!(30));
    assert_eq!(details.limit.layer, SettingsLayer::Default);
}

trait ExtractDeadline {
    fn clone_for_assert(&self) -> (ErrorCode, DeadlineExceededDetails);
}

impl ExtractDeadline for Error {
    fn clone_for_assert(&self) -> (ErrorCode, DeadlineExceededDetails) {
        (self.code(), self.details().unwrap())
    }
}

/// Default `max_listener_queue` is `1_024`, and a slow Session event stream
/// past its configured listener queue loses only its own excess events with
/// `listener_events_lost` while other streams and capped calls keep moving.
///
/// Covers: `setting:connection.max_listener_queue`, `error:listener_events_lost`
#[test]
fn listener_queue_default_and_overflow_under_capped_connection() {
    assert_eq!(ListenerQueue::default().get(), 1_024);

    let (network, incoming) = scripted();
    let (other_page, held_pages, lost_err, ended, info_ok) =
        goodfetch_test_support::runtime().block_on(async {
            let client = async {
                let (connection, _) = ClientConnection::open_within(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &network,
                    &Endpoint::InMemory,
                    hello(),
                    ConnectTimeout::off(),
                    ListenerQueue::new(2).unwrap(),
                    None,
                    None,
                )
                .await
                .unwrap();
                let run = connection.start().await.unwrap();
                let first = run.new_session().await.unwrap();
                let second = run.new_session().await.unwrap();
                let mut firsts = first.events(events::Page);
                let mut seconds = second.events(events::Page);
                // First poll of `firsts` registers `events.subscribe` and `session.on`
                // without draining the events the peer publishes once both listen.
                {
                    let mut prime = pin!(firsts.next());
                    std::future::poll_fn(|cx| {
                        assert!(prime.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                }

                // Reading Session 2 succeeds even while Session 1's queue overflows.
                let other_page = seconds.next().await.unwrap().unwrap().id().0.clone();
                let info_ok = numbered(&connection, 99).await.is_ok();
                let held_pages = [
                    firsts.next().await.unwrap().unwrap().id().0.clone(),
                    firsts.next().await.unwrap().unwrap().id().0.clone(),
                ];
                let lost_err = firsts.next().await.unwrap().unwrap_err();
                let ended = firsts.next().await.is_none();

                drop(firsts);
                drop(seconds);
                run.close().await.unwrap();
                connection.close().await.unwrap();
                (other_page, held_pages, lost_err, ended, info_ok)
            };
            let peer = async {
                let (mut lines, mut writer) = incoming.accept().await;
                let greeting = lines.next_line().await.unwrap().unwrap();
                // Cap 2 leaves room for `events.subscribe` plus concurrent calls.
                writer
                    .write_all(&reply(&greeting, &capped(2)))
                    .await
                    .unwrap();

                let mut sub_id: Option<Value> = None;
                let mut session_count = 0_u64;
                let mut on_count = 0_u64;
                while let Some(line) = lines.next_line().await.unwrap() {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap();
                    if req.get("id").is_none() {
                        if method == CANCEL
                            && sub_id.as_ref() == Some(&req["params"]["id"])
                            && let Some(id) = sub_id.take()
                        {
                            let end = json!({"jsonrpc": "2.0", "id": id, "result": {}});
                            writer
                                .write_all(format!("{end}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        continue;
                    }
                    match method {
                        "run.start" => {
                            writer
                                .write_all(&reply(
                                    &line,
                                    &json!({
                                        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
                                        "lifecycle": "running",
                                        "needs": "collie",
                                        "started_as": "new",
                                    }),
                                ))
                                .await
                                .unwrap();
                        }
                        "run.abort" => {
                            writer
                                .write_all(&reply(
                                    &line,
                                    &json!({
                                        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
                                        "lifecycle": "stopped",
                                        "verdict": "verified",
                                        "completeness": "incomplete",
                                        "stop_reason": {"kind": "abort", "by": "client"},
                                        "started_at": "2026-01-01T00:00:00Z",
                                        "ended_at": "2026-01-01T00:00:00Z",
                                        "usage": {
                                            "model": {"calls": 0, "tokens": 0, "input_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0, "price": null},
                                            "browser_time": 0,
                                            "proxy_bytes": 0,
                                            "requests": 0,
                                        },
                                    }),
                                ))
                                .await
                                .unwrap();
                        }
                        "run.new_session" => {
                            session_count += 1;
                            writer
                                .write_all(&reply(
                                    &line,
                                    &json!({"session_id": format!("session-{session_count}")}),
                                ))
                                .await
                                .unwrap();
                        }
                        "events.subscribe" => {
                            sub_id = Some(req["id"].clone());
                        }
                        "session.on" => {
                            on_count += 1;
                            writer.write_all(&reply(&line, &json!({}))).await.unwrap();
                            if on_count == 2
                                && let Some(id) = &sub_id
                            {
                                // Publish 5 pages for session-1 (queue cap 2 -> 3 lost) + 1 for session-2.
                                let batch = json!({
                                    "jsonrpc": "2.0",
                                    "method": "$/events",
                                    "params": {
                                        "id": id,
                                        "events": [
                                            {"position": 1, "event": "session.page", "data": {"session_id": "session-1", "page_id": "p-1"}},
                                            {"position": 2, "event": "session.page", "data": {"session_id": "session-1", "page_id": "p-2"}},
                                            {"position": 3, "event": "session.page", "data": {"session_id": "session-1", "page_id": "p-3"}},
                                            {"position": 4, "event": "session.page", "data": {"session_id": "session-1", "page_id": "p-4"}},
                                            {"position": 5, "event": "session.page", "data": {"session_id": "session-1", "page_id": "p-5"}},
                                            {"position": 6, "event": "session.page", "data": {"session_id": "session-2", "page_id": "p-other"}},
                                        ]
                                    }
                                });
                                writer
                                    .write_all(format!("{batch}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                        }
                        _ => {
                            writer.write_all(&reply(&line, &json!({}))).await.unwrap();
                        }
                    }
                }
                writer.shutdown().await.unwrap();
            };
            tokio::join!(client, peer).0
        });

    assert!(!lost_err.retryable());
    assert_eq!(
        (
            other_page.as_str(),
            held_pages,
            lost_err.code(),
            lost_err.details::<ListenerEventsLostDetails>(),
            ended,
            info_ok,
        ),
        (
            "p-other",
            ["p-1".to_owned(), "p-2".to_owned()],
            ErrorCode::LISTENER_EVENTS_LOST,
            Some(ListenerEventsLostDetails {
                event: "session.page".to_owned(),
                lost: 3,
            }),
            true,
            true,
        )
    );
}

/// Multi-Run selection review, stale-review rejection, empty fast-path,
/// per-entry isolation, pre-dispatch Effect-approval revocation, and
/// `detached` eligibility on `recipe.start` (#4832 AC1, AC3, AC4).
#[test]
fn selected_runs_review_isolation_revocation_and_detached() {
    use goodfetch_collie_client::{
        DispatchDecision, RunSelection, SelectedRunSpec, StartRunOutcome, StartSelectionOptions,
        UnsentReason,
    };
    use goodfetch_protocol::run::Tags;

    let runtime = goodfetch_test_support::runtime();
    let (wire_methods, wire_run_ids, wire_detached) = runtime.block_on(async {
        let (network, incoming) = scripted();
        let client = async move {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();

            // Empty selection -> 0 wire calls.
            let empty = RunSelection::new();
            let empty_review = empty.review();
            assert!(empty_review.is_empty());
            let empty_outcomes = connection
                .start_selection(&empty, &empty_review, StartSelectionOptions::new())
                .await
                .unwrap();
            assert!(empty_outcomes.is_empty());

            // 3 entries: 2 selected with isolated Sessions/credentials/approvals, 1 deselected.
            let mut selection = RunSelection::new();
            let p0 = selection.add(
                SelectedRunSpec::run()
                    .label("acct-a")
                    .tags(Tags::parse(["acct-a"]).unwrap())
                    .session_name("session-a")
                    .credential("token_ref", "cred-a")
                    .approve_effect("submit"),
            );
            let p1 = selection.add(
                SelectedRunSpec::recipe("checkout")
                    .detached(true)
                    .label("acct-b")
                    .tags(Tags::parse(["acct-b"]).unwrap())
                    .session_name("session-b")
                    .credential("token_ref", "cred-b")
                    .approve_effect("submit"),
            );
            let p2 = selection.add(SelectedRunSpec::run().label("acct-c"));
            selection.deselect(p2).unwrap();

            let stale_review = selection.review();
            assert_eq!(stale_review.len(), 2);
            assert_ne!(
                stale_review.planned()[0].run_id,
                stale_review.planned()[1].run_id
            );
            assert_eq!(stale_review.planned()[0].run_id.as_str().len(), 26);
            assert_eq!(stale_review.planned()[1].run_id.as_str().len(), 26);

            // Any mutation invalidates stale review unsent (0 wire calls).
            selection
                .set_effect_approvals(p0, ["submit", "notify"])
                .unwrap();
            let stale_err = connection
                .start_selection(&selection, &stale_review, StartSelectionOptions::new())
                .await
                .unwrap_err();
            assert_eq!(stale_err.code().as_str(), "invalid_params");

            // Re-review; revoke p1's Effect approval right when p1 becomes eligible.
            let review = selection.review();
            let (checks_tx, mut checks_rx) = mpsc::channel::<usize>(64);
            let outcomes = connection
                .start_selection(
                    &selection,
                    &review,
                    StartSelectionOptions::new()
                        .max_concurrency(1)
                        .authorize(move |planned| {
                            let _ = checks_tx.try_send(planned.position);
                            if planned.position == p0 {
                                assert_eq!(planned.spec.session_name.as_deref(), Some("session-a"));
                                assert_eq!(
                                    planned
                                        .spec
                                        .credentials
                                        .get("token_ref")
                                        .map(String::as_str),
                                    Some("cred-a")
                                );
                                DispatchDecision::allow()
                            } else {
                                assert_eq!(planned.position, p1);
                                assert_eq!(planned.spec.session_name.as_deref(), Some("session-b"));
                                assert_eq!(
                                    planned
                                        .spec
                                        .credentials
                                        .get("token_ref")
                                        .map(String::as_str),
                                    Some("cred-b")
                                );
                                DispatchDecision::effect_approval_revoked("submit", "revoked")
                            }
                        }),
                )
                .await
                .unwrap();
            assert_eq!(checks_rx.try_recv().ok(), Some(p0));
            assert_eq!(checks_rx.try_recv().ok(), Some(p1));
            assert!(checks_rx.try_recv().is_err());
            assert_eq!(outcomes.len(), 2);
            match &outcomes[0] {
                StartRunOutcome::Started {
                    position,
                    run_id,
                    run,
                } => {
                    assert_eq!(*position, p0);
                    assert_eq!(run_id, &review.planned()[0].run_id);
                    assert_eq!(run.id(), run_id);
                }
                other => panic!("expected Started for p0, got {other:?}"),
            }
            match &outcomes[1] {
                StartRunOutcome::Unsent {
                    position,
                    run_id,
                    reason,
                    error,
                } => {
                    assert_eq!(*position, p1);
                    assert_eq!(run_id, &review.planned()[1].run_id);
                    assert_eq!(
                        reason,
                        &UnsentReason::EffectApprovalRevoked {
                            effect: "submit".to_owned(),
                            reason: "revoked".to_owned(),
                        }
                    );
                    assert!(error.is_none());
                }
                other => panic!("expected Unsent for p1, got {other:?}"),
            }

            // Now allow p1 alone (detached recipe.start) and verify closing/dropping sends no run.abort.
            selection.deselect(p0).unwrap();
            let detached_review = selection.review();
            assert_eq!(detached_review.len(), 1);
            let detached_outcomes = connection
                .start_selection(&selection, &detached_review, StartSelectionOptions::new())
                .await
                .unwrap();
            match &detached_outcomes[0] {
                StartRunOutcome::Started { run, .. } => {
                    run.close().await.unwrap();
                }
                other => panic!("expected Started for detached recipe, got {other:?}"),
            }
            drop(outcomes);
            drop(detached_outcomes);
            connection.close().await.unwrap();
        };

        let peer = async move {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello_line = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&hello_line, &said()))
                .await
                .unwrap();
            let mut methods = Vec::new();
            let mut run_ids = Vec::new();
            let mut detached_flags = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap_or_default().to_owned();
                if method == "run.start" || method == "recipe.start" {
                    let run_id = req["params"]["run_id"].as_str().unwrap().to_owned();
                    run_ids.push(run_id.clone());
                    detached_flags.push(req["params"]["detached"].as_bool());
                    methods.push(method);
                    writer
                        .write_all(&reply(
                            &line,
                            &json!({
                                "run_id": run_id,
                                "started_as": "new",
                                "lifecycle": "running",
                                "needs": "collie",
                            }),
                        ))
                        .await
                        .unwrap();
                } else {
                    methods.push(method);
                    if req.get("id").is_some() {
                        let _ = writer.write_all(&reply(&line, &json!({}))).await;
                    }
                }
            }
            let _ = writer.shutdown().await;
            (methods, run_ids, detached_flags)
        };
        tokio::join!(client, peer).1
    });

    assert_eq!(wire_run_ids.len(), 2);
    assert_eq!(wire_detached, vec![None, Some(true)]);
    assert_eq!(
        wire_methods
            .iter()
            .filter(|method| method.as_str() == "run.abort")
            .count(),
        1,
        "only the non-detached Run sends run.abort; detached recipe.start sends none: {wire_methods:?}"
    );
}

/// Multi-Run selection exercises `#4870` negotiated cap, engine refusal,
/// queued cancellation, queued deadline expiry (`waited_for = calls_in_flight`),
/// and client overload (`connection_overloaded`) with zero wire sends for
/// unsent entries (#4832 AC2, AC4).
#[test]
fn selected_runs_refusal_queued_cancel_expiry_and_overload() {
    use goodfetch_collie_client::{
        RunSelection, SelectedRunSpec, SelectionCancel, StartRunOutcome, StartSelectionOptions,
        UnsentReason,
    };

    let runtime = goodfetch_test_support::runtime();
    let wire_starts = runtime.block_on(async {
        let (network, incoming) = scripted();
        let (hold_ready_tx, hold_ready_rx) = tokio::sync::oneshot::channel();
        let (release_hold_tx, release_hold_rx) = tokio::sync::oneshot::channel();

        let client = async move {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello_with(json!({ "connection": { "max_pending_calls": 2 } })),
            )
            .await
            .unwrap();

            // 1. Engine refusal (`run_in_use`) on position 0 + success on position 1.
            let mut refusal_sel = RunSelection::new();
            refusal_sel.add(SelectedRunSpec::run().label("refused"));
            refusal_sel.add(SelectedRunSpec::run().label("ok"));
            let refusal_review = refusal_sel.review();
            let refusal_outcomes = connection
                .start_selection(&refusal_sel, &refusal_review, StartSelectionOptions::new())
                .await
                .unwrap();
            assert!(matches!(
                &refusal_outcomes[0],
                StartRunOutcome::Refused { error, .. } if error.code() == ErrorCode::RUN_IN_USE
            ));
            assert!(matches!(
                &refusal_outcomes[1],
                StartRunOutcome::Started { .. }
            ));
            drop(refusal_outcomes);

            // 2. Hold the single in-flight slot (`max_calls_in_flight = 1`), then
            //    verify queued expiry (`waited_for = calls_in_flight`) and queued
            //    cancellation both stay `Unsent` with 0 wire sends!
            let hold = connection.call::<Value>(ENGINE_INFO.name, &json!({}));
            let hold_fut = hold.into_future();
            tokio::pin!(hold_fut);

            let mut queued_sel = RunSelection::new();
            queued_sel.add(SelectedRunSpec::run().label("will-expire"));
            let queued_review = queued_sel.review();

            let mut cancel_sel = RunSelection::new();
            cancel_sel.add(SelectedRunSpec::run().label("will-cancel"));
            let cancel_review = cancel_sel.review();
            let cancel = SelectionCancel::new();

            let mut overload_sel = RunSelection::new();
            overload_sel.add(SelectedRunSpec::run().label("queued-1"));
            overload_sel.add(SelectedRunSpec::run().label("queued-2"));
            overload_sel.add(SelectedRunSpec::run().label("overloaded-3"));
            let overload_review = overload_sel.review();
            let overload_cancel = SelectionCancel::new();

            let ((), (expired, cancelled, overloaded)) = tokio::join!(
                async {
                    let _ = hold_fut.await;
                },
                async {
                    hold_ready_rx.await.unwrap();

                    // Queued expiry behind `max_calls_in_flight = 1`.
                    let expired = connection
                        .start_selection(
                            &queued_sel,
                            &queued_review,
                            StartSelectionOptions::new()
                                .dispatch_timeout(Duration::from_millis(50)),
                        )
                        .await
                        .unwrap();

                    // Queued cancellation behind `max_calls_in_flight = 1`.
                    let cancel_handle = cancel.clone();
                    let cancelled_fut = connection.start_selection(
                        &cancel_sel,
                        &cancel_review,
                        StartSelectionOptions::new().cancel(cancel),
                    );
                    let cancelled = tokio::join!(cancelled_fut, async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        cancel_handle.cancel();
                    })
                    .0
                    .unwrap();

                    // Overload (`max_pending_calls = 2`: hold + queued-1 + queued-2 fill
                    // the pending bound; overloaded-3 hits `connection_overloaded` unsent!).
                    let overload_cancel_handle = overload_cancel.clone();
                    let overloaded = tokio::join!(
                        connection.start_selection(
                            &overload_sel,
                            &overload_review,
                            StartSelectionOptions::new()
                                .max_concurrency(3)
                                .cancel(overload_cancel),
                        ),
                        async {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            overload_cancel_handle.cancel();
                        }
                    )
                    .0
                    .unwrap();

                    let _ = release_hold_tx.send(());
                    (expired, cancelled, overloaded)
                }
            );

            assert!(matches!(
                &expired[0],
                StartRunOutcome::Unsent {
                    reason: UnsentReason::QueueExpired { waited_for },
                    ..
                } if waited_for == "calls_in_flight"
            ));
            assert!(matches!(
                &cancelled[0],
                StartRunOutcome::Unsent {
                    reason: UnsentReason::Cancelled,
                    ..
                }
            ));
            assert!(
                overloaded.iter().any(|outcome| matches!(
                    outcome,
                    StartRunOutcome::Unsent {
                        reason: UnsentReason::Overloaded,
                        ..
                    }
                )),
                "expected at least one Overloaded outcome, got {overloaded:?}"
            );

            connection.close().await.unwrap();
        };

        let peer = async move {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello_line = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&hello_line, &capped(1)))
                .await
                .unwrap();
            let mut starts_seen = 0_usize;
            let mut hold_tx = Some(hold_ready_tx);
            let mut release_rx = Some(release_hold_rx);
            while let Some(line) = lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                match req["method"].as_str().unwrap_or_default() {
                    "run.start" => {
                        starts_seen += 1;
                        let run_id = req["params"]["run_id"].as_str().unwrap();
                        if starts_seen == 1 {
                            let err = json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "error": {
                                    "code": -32000,
                                    "message": "run is in use",
                                    "data": {
                                        "code": "run_in_use",
                                        "retryable": true,
                                        "run_id": run_id,
                                    }
                                }
                            });
                            writer
                                .write_all(format!("{err}\n").as_bytes())
                                .await
                                .unwrap();
                        } else {
                            writer
                                .write_all(&reply(
                                    &line,
                                    &json!({
                                        "run_id": run_id,
                                        "started_as": "new",
                                        "lifecycle": "running",
                                        "needs": "collie",
                                    }),
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    "engine.info" => {
                        if let Some(tx) = hold_tx.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_rx.take() {
                            let _ = rx.await;
                        }
                        writer.write_all(&reply(&line, &json!({}))).await.unwrap();
                    }
                    _ => {
                        if req.get("id").is_some() {
                            let _ = writer.write_all(&reply(&line, &json!({}))).await;
                        }
                    }
                }
            }
            let _ = writer.shutdown().await;
            starts_seen
        };

        tokio::join!(client, peer).1
    });

    assert_eq!(
        wire_starts, 2,
        "only the first 2 starts (1 refused + 1 ok) should ever hit the wire; queued expiry, cancellation, and overload send 0 starts"
    );
}

/// Extreme wire timeouts (`ExplicitEngine` and `ResolvedSetting`) and
/// `Deadline::Client` values exceeding `MAX_LOCAL_DEADLINE_MS` (such as
/// `100_000_000_000` ms and `u64::MAX`) must not panic `DelayQueue`, must keep
/// wire `timeout` intact on the wire, and must stay cancellable on drop or
/// close (#5156).
#[test]
fn extreme_timeouts_do_not_panic_delay_queue_keep_wire_timeout_and_stay_cancellable() {
    let (network, incoming) = scripted();
    let huge_ms: u64 = 100_000_000_000;
    let max_ms: u64 = u64::MAX;

    let (observed_wire_timeouts, saw_cancel, close_err_code) = goodfetch_test_support::runtime()
        .block_on(async {
            let (drop_seen_tx, drop_seen_rx) = tokio::sync::oneshot::channel::<()>();
            let (close_seen_tx, close_seen_rx) = tokio::sync::oneshot::channel::<()>();

            let client = async {
                let (connection, _) = ClientConnection::open(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &network,
                    &Endpoint::InMemory,
                    hello(),
                )
                .await
                .unwrap();

                // 1) ExplicitEngine above MAX_LOCAL_DEADLINE_MS: wire timeout intact, completes.
                let explicit_huge: Value = connection
                    .call::<Value>(PAGE_GOTO.name, &json!({ "case": "explicit_huge" }))
                    .wire_timeout("timeout.navigation")
                    .timeout(Duration::from_millis(huge_ms))
                    .await
                    .unwrap();
                assert_eq!(explicit_huge["ok"], true);

                // 2) ExplicitEngine at u64::MAX via raw_call: wire timeout intact, cancellable on drop.
                {
                    let mut dropped = connection
                        .raw_call(PAGE_GOTO.name)
                        .params(json!({ "case": "explicit_max_drop", "timeout": max_ms }))
                        .into_future();
                    std::future::poll_fn(|cx| {
                        assert!(dropped.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    drop_seen_rx.await.unwrap();
                }

                // 3) ResolvedSetting above MAX_LOCAL_DEADLINE_MS (100_000_000_000 ms & u64::MAX).
                let resolved_huge: Value = connection
                    .call::<Value>(PAGE_GOTO.name, &json!({ "case": "resolved_huge" }))
                    .wire_timeout("timeout.navigation")
                    .await
                    .unwrap();
                assert_eq!(resolved_huge["ok"], true);

                let resolved_max: Value = connection
                    .call::<Value>(PAGE_GOTO.name, &json!({ "case": "resolved_max" }))
                    .wire_timeout("timeout.action")
                    .await
                    .unwrap();
                assert_eq!(resolved_max["ok"], true);

                // 4) Deadline::Client above MAX_LOCAL_DEADLINE_MS: completes cleanly.
                let client_huge: Value = connection
                    .call::<Value>(ENGINE_INFO.name, &json!({ "case": "client_huge" }))
                    .timeout(Duration::from_millis(huge_ms))
                    .await
                    .unwrap();
                assert_eq!(client_huge["ok"], true);

                // 5) Deadline::Client at u64::MAX: stays alive and cancels cleanly on connection close.
                let mut client_max = connection
                    .call::<Value>(ENGINE_INFO.name, &json!({ "case": "client_max_close" }))
                    .timeout(Duration::from_millis(max_ms))
                    .into_future();
                std::future::poll_fn(|cx| {
                    assert!(client_max.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                close_seen_rx.await.unwrap();

                connection.close().await.unwrap();
                client_max.await.unwrap_err().code()
            };

            let peer = async move {
                let (mut lines, mut writer) = incoming.accept().await;
                let greeting = lines.next_line().await.unwrap().unwrap();
                let timeouts = json!([
                    { "key": "timeout.navigation", "value": huge_ms, "layer": "default" },
                    { "key": "timeout.action", "value": max_ms, "layer": "default" },
                ]);
                writer
                    .write_all(&reply(&greeting, &capped_with_timeouts(4, timeouts)))
                    .await
                    .unwrap();

                let mut wire_timeouts = Vec::new();
                let mut cancel_seen = false;
                let mut dropped_id = None;
                let mut drop_seen_tx = Some(drop_seen_tx);
                let mut close_seen_tx = Some(close_seen_tx);

                while let Some(line) = lines.next_line().await.unwrap() {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    if msg["method"] == CANCEL {
                        if dropped_id.as_ref() == Some(&msg["params"]["id"]) {
                            cancel_seen = true;
                        }
                        continue;
                    }
                    let case = msg["params"]["case"].as_str().unwrap_or_default();
                    if let Some(t) = msg["params"].get("timeout").and_then(Value::as_u64) {
                        wire_timeouts.push((case.to_owned(), t));
                    }
                    match case {
                        "explicit_max_drop" => {
                            dropped_id = Some(msg["id"].clone());
                            if let Some(tx) = drop_seen_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        "client_max_close" => {
                            if let Some(tx) = close_seen_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        _ => {
                            writer
                                .write_all(&reply(&line, &json!({ "ok": true })))
                                .await
                                .unwrap();
                        }
                    }
                }
                let _ = writer.shutdown().await;
                (wire_timeouts, cancel_seen)
            };

            let (close_code, (wire_timeouts, saw_cancel)) = tokio::join!(client, peer);
            (wire_timeouts, saw_cancel, close_code)
        });

    assert_eq!(
        observed_wire_timeouts,
        vec![
            ("explicit_huge".to_owned(), huge_ms),
            ("explicit_max_drop".to_owned(), max_ms),
        ]
    );
    assert!(
        saw_cancel,
        "dropping an untimed extreme-timeout call must still send $/cancel"
    );
    assert_eq!(close_err_code, ErrorCode::CALL_CANCELLED);
}

/// Empty-queue timer wheel resets allow arming timers after multi-year uptime
/// (past `DelayQueue`'s `(1 << 36) - 1` ms wheel horizon), including across
/// remote Daemon reconnect `rearm_for_hold` (#5156).
#[test]
fn empty_wheel_resets_past_delay_queue_horizon_and_across_relink_hold() {
    struct MultiDial(mpsc::Sender<(PeerLines, PeerWriter)>);

    impl Dial for MultiDial {
        fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
            let tx = self.0.clone();
            Box::pin(async move {
                let (client, peer) = tokio::io::duplex(64 * 1024);
                let (reader, writer) = tokio::io::split(client);
                let (input, output) = tokio::io::split(peer);
                let lines = BufReader::new(input).lines();
                tx.send((lines, output)).await.map_err(io::Error::other)?;
                Ok(Link::new(reader, writer))
            })
        }
    }

    let (incoming_tx, mut incoming_rx) = mpsc::channel(4);
    let network = Network::in_memory(MultiDial(incoming_tx));
    let past_horizon = Duration::from_millis((1_u64 << 36) + 60_000);
    let exposed = Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 7878,
        authority: "127.0.0.1:7878".to_owned(),
        tls: false,
        ca_file: None,
    });

    let (queued_err, relink_err) = goodfetch_test_support::runtime().block_on(async {
        let (hold_ready_tx, hold_ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_hold_tx, release_hold_rx) = tokio::sync::oneshot::channel::<()>();
        let (relink_call_sent_tx, relink_call_sent_rx) = tokio::sync::oneshot::channel::<()>();
        let (allow_link2_tx, allow_link2_rx) = tokio::sync::oneshot::channel::<()>();

        let client = async {
            let (connection, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed,
                hello(),
                ConnectTimeout::off(),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();

            // 1) Arm and complete an initial timed call at t=0 so the wheel epoch starts at 0.
            let initial: Value = connection
                .call::<Value>(ENGINE_INFO.name, &json!({ "step": "prime" }))
                .timeout(Duration::from_millis(500))
                .await
                .unwrap();
            assert_eq!(initial["ok"], true);

            // 2) Advance > 2.17 years while the timer queue is empty, then queue a 50ms call.
            tokio::time::advance(past_horizon).await;
            let mut blocker = connection
                .call::<Value>(ENGINE_INFO.name, &json!({ "step": "blocker" }))
                .into_future();
            std::future::poll_fn(|cx| {
                assert!(blocker.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            hold_ready_rx.await.unwrap();

            let queued_err = connection
                .call::<Value>(ENGINE_INFO.name, &json!({ "step": "queued_after_horizon" }))
                .timeout(Duration::from_millis(50))
                .await
                .unwrap_err()
                .clone_for_assert();

            let _ = release_hold_tx.send(());
            assert!(blocker.await.is_ok());

            // 3) Send a resendable read with a resolved engine-kept timeout (5_000 ms),
            //    advance > 2.17 years while its local timer is stopped (engine_keeps),
            //    then drop the link so `Calls::hold` invokes `rearm_for_hold`.
            let mut held_call = connection
                .call::<Value>(ENGINE_INFO.name, &json!({ "step": "held_across_horizon" }))
                .wire_timeout("timeout.navigation")
                .into_future();
            std::future::poll_fn(|cx| {
                assert!(held_call.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            relink_call_sent_rx.await.unwrap();

            let relink_err = held_call.await.unwrap_err().clone_for_assert();
            let _ = allow_link2_tx.send(());
            connection.close().await.unwrap();
            (queued_err, relink_err)
        };

        let peer = async move {
            let timeouts = json!([
                { "key": "timeout.navigation", "value": 5_000, "layer": "default" },
            ]);
            let (mut lines1, mut writer1) = incoming_rx.recv().await.unwrap();
            let greeting1 = lines1.next_line().await.unwrap().unwrap();
            writer1
                .write_all(&reply(&greeting1, &capped_with_timeouts(1, timeouts)))
                .await
                .unwrap();

            // Prime call
            let prime = lines1.next_line().await.unwrap().unwrap();
            writer1
                .write_all(&reply(&prime, &json!({ "ok": true })))
                .await
                .unwrap();

            // Blocker call
            let blocker = lines1.next_line().await.unwrap().unwrap();
            let _ = hold_ready_tx.send(());
            release_hold_rx.await.unwrap();
            writer1
                .write_all(&reply(&blocker, &json!({ "ok": true })))
                .await
                .unwrap();

            // Resendable call with engine-kept 5_000 ms timeout; advance > 2.17 years,
            // then drop link 1 so `Calls::hold` calls `rearm_for_hold`.
            let _held = lines1.next_line().await.unwrap().unwrap();
            let _ = relink_call_sent_tx.send(());
            tokio::time::advance(past_horizon).await;
            drop(writer1);
            drop(lines1);

            // Delay answering link 2's hello until after the held call's 5_000 ms expires.
            let (mut lines2, mut writer2) = incoming_rx.recv().await.unwrap();
            let greeting2 = lines2.next_line().await.unwrap().unwrap();
            let _ = allow_link2_rx.await;
            let _ = writer2.write_all(&reply(&greeting2, &capped(1))).await;
            let _ = writer2.shutdown().await;
        };

        tokio::join!(client, peer).0
    });

    assert_eq!(queued_err.0, ErrorCode::DEADLINE_EXCEEDED);
    assert_eq!(queued_err.1.waited_for, WaitedFor::CALLS_IN_FLIGHT);
    assert_eq!(relink_err.0, ErrorCode::DEADLINE_EXCEEDED);
    assert_eq!(relink_err.1.waited_for, WaitedFor::HELLO);
    assert_eq!(relink_err.1.limit.key, "timeout.navigation");
    assert_eq!(relink_err.1.limit.value, json!(5_000));
}

/// Submitting a timed call from outside any Tokio runtime stamps cleanly using
/// the Connection's runtime handle without panicking (ADR 0081, #5198) and
/// honors the admission-time deadline against the paused clock.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test spawns an in-memory peer and non-Tokio OS thread to verify admission-time deadlines"
)]
fn timed_call_submitted_from_non_tokio_thread_stamps_without_panicking() {
    let (network, incoming) = scripted();
    let rt = goodfetch_test_support::runtime();
    let blocker_arrived = Arc::new(tokio::sync::Notify::new());
    let peer_blocker_arrived = Arc::clone(&blocker_arrived);
    let (connection, peer_task) = rt.block_on(async {
        let peer_task = tokio::spawn(async move {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&greeting, &capped(1)))
                .await
                .unwrap();

            // Hold the single max_calls_in_flight=1 slot until caller closes.
            let first = lines.next_line().await.unwrap().unwrap();
            let first_json: Value = serde_json::from_str(&first).unwrap();
            assert_eq!(first_json["params"]["step"], "blocker");
            peer_blocker_arrived.notify_one();

            // Wait for the client to close without replying to blocker.
            let rest = lines.next_line().await.unwrap();
            assert!(
                rest.is_none(),
                "expired non-Tokio call must never be written to the wire, got {rest:?}"
            );
            let _ = writer.shutdown().await;
        });

        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &network,
            &Endpoint::InMemory,
            hello(),
        )
        .await
        .unwrap();
        (connection, peer_task)
    });

    // Occupy the single in-flight slot and keep `blocker` alive in a local binding
    // until after `connection.close()` so it neither cancels early nor leaks.
    let mut blocker = Box::pin(
        connection
            .call::<Value>(ENGINE_INFO.name, &json!({ "step": "blocker" }))
            .into_future(),
    );
    rt.block_on(async {
        std::future::poll_fn(|cx| {
            assert!(blocker.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        blocker_arrived.notified().await;
    });

    // Submit a timed call from a plain OS thread (NOT inside any Tokio runtime!).
    let conn_bg = connection.clone();
    let mut non_tokio_fut = thread::spawn(move || {
        let mut fut = conn_bg
            .call::<Value>(PAGE_GOTO.name, &json!({ "step": "from_os_thread" }))
            .wire_timeout("timeout.navigation")
            .timeout(Duration::from_millis(120))
            .into_future();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "first poll submits timed call on non-Tokio thread without panicking"
        );
        fut
    })
    .join()
    .expect("non-Tokio thread timed call submission must not panic");

    // Advance the Connection's paused clock past the 120 ms deadline stamped on the OS thread.
    let err = rt.block_on(async {
        tokio::time::advance(Duration::from_millis(130)).await;
        let err = (&mut non_tokio_fut).await.unwrap_err();
        connection.close().await.unwrap();
        peer_task.await.unwrap();
        err
    });
    drop(blocker);

    let details: DeadlineExceededDetails = err.details().unwrap();
    assert_eq!(err.code(), ErrorCode::DEADLINE_EXCEEDED);
    assert_eq!(details.waited_for, WaitedFor::CALLS_IN_FLIGHT);
    assert_eq!(details.limit.key, "timeout.navigation");
    assert_eq!(details.limit.value, json!(120));
    assert!(details.elapsed >= 120, "elapsed={}", details.elapsed);
}
