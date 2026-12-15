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
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode, Reply};
use goodfetch_protocol::connection::{
    CANCEL, ConnectionOverloadedDetails, DeadlineExceededDetails, HelloParams, OverloadedBound,
    TOO_MANY_CALLS, WaitedFor,
};
use goodfetch_protocol::engine::ENGINE_INFO;
use goodfetch_protocol::page::PAGE_GOTO;
use goodfetch_protocol::settings::{RunOrigin, SettingInvalidDetails, SettingsLayer};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};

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

/// The first reader queues `events.subscribe` (65 bytes), its initial
/// `$/credit` (69) and `session.on` for `session-1` (98), including each
/// newline. No task runs between joining and polling the reader.
///
/// Covers: `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[rstest::rstest]
#[case::one_byte_short(231, Some(OverloadedBound::QueuedWriteBytes))]
#[case::exact_fit(232, None)]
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
