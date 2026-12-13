//! Deterministic benchmark scenarios for `goodfetch-cdp` (ADR 0071):
//! NUL-delimited pipe framing, command encode/send/answer round trips, and
//! multi-subscriber event fan-out with single shared params decoding.
#![expect(
    clippy::disallowed_methods,
    reason = "bench scenarios run local in-memory tasks on a benchmark Tokio runtime (ADR 0071)"
)]

use std::time::Duration;

use goodfetch_cdp::generated::runtime::{EvaluateParams, ExecutionContextDestroyedEvent};
use goodfetch_cdp::{Connection, Framer, SessionId};
use goodfetch_counted_work::CountedWork;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Fixed target session ID used by the command and event-fanout benchmarks.
const SESSION_ID: &str = "BENCH-SESSION-1";

/// Builds `count` deterministic NUL-delimited CDP frames (a realistic mix of
/// command answers and page/runtime events) for pipe-framing benchmarks.
pub(crate) fn framed_payload(count: usize) -> Vec<u8> {
    let mut payload = Vec::with_capacity(count * 160);
    for index in 0..count {
        let message = match index % 3 {
            0 => format!(
                "{{\"id\":{},\"sessionId\":\"{SESSION_ID}\",\"result\":{{\"result\":{{\"type\":\"string\",\"value\":\"frame-{index}\"}}}}}}",
                index + 1
            ),
            1 => format!(
                "{{\"method\":\"Runtime.executionContextDestroyed\",\"sessionId\":\"{SESSION_ID}\",\"params\":{{\"executionContextId\":{},\"executionContextUniqueId\":\"ctx-{index}\"}}}}",
                index + 1
            ),
            _ => format!(
                "{{\"method\":\"DOM.shadowRootPushed\",\"sessionId\":\"{SESSION_ID}\",\"params\":{{\"hostId\":{},\"root\":{{\"nodeId\":{},\"backendNodeId\":{},\"nodeType\":11,\"nodeName\":\"#document-fragment\",\"localName\":\"\",\"nodeValue\":\"\",\"shadowRootType\":\"closed\"}}}}}}",
                index + 1,
                index + 1000,
                index + 2000
            ),
        };
        payload.extend_from_slice(message.as_bytes());
        payload.push(0);
    }
    payload
}

/// Feeds `payload` in 4 KiB pipe chunks through [`Framer`] and returns total
/// framed message bytes yielded.
pub(crate) fn frame_messages(payload: &[u8]) -> usize {
    let mut framer = Framer::default();
    let mut bytes = 0usize;
    for chunk in payload.chunks(4_096) {
        framer.push(chunk);
        while let Some(frame) = framer
            .next_frame()
            .expect("invariant: deterministic fixture frames fit MAX_FRAME")
        {
            bytes += frame.len();
        }
    }
    bytes
}

/// Runs `count` typed CDP command round trips (`Runtime.evaluate`) over an
/// in-memory duplex pipe through [`Connection`] and [`Driver`].
pub(crate) fn command_round_trips(count: usize) -> usize {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("invariant: current-thread bench runtime starts");
    runtime.block_on(async move {
        let (client_read, mut browser_write) = tokio::io::duplex(64 * 1024);
        let (mut browser_read, client_write) = tokio::io::duplex(64 * 1024);
        let (connection, driver) =
            Connection::new(client_read, client_write, CountedWork::default(), None);
        let session = SessionId(SESSION_ID.to_owned());

        let browser = tokio::spawn(async move {
            let mut framer = Framer::default();
            let mut buf = [0u8; 8_192];
            let mut answered = 0usize;
            while answered < count {
                let read = browser_read
                    .read(&mut buf)
                    .await
                    .expect("invariant: duplex read succeeds");
                if read == 0 {
                    break;
                }
                framer.push(&buf[..read]);
                while let Some(frame) = framer
                    .next_frame()
                    .expect("invariant: outgoing command fits MAX_FRAME")
                {
                    let req: serde_json::Value =
                        serde_json::from_slice(&frame).expect("invariant: valid outgoing JSON");
                    let id = req["id"]
                        .as_u64()
                        .expect("invariant: command carries numeric id");
                    let reply = format!(
                        "{{\"id\":{id},\"sessionId\":\"{SESSION_ID}\",\"result\":{{\"result\":{{\"type\":\"number\",\"value\":{id}}}}}}}\0"
                    );
                    browser_write
                        .write_all(reply.as_bytes())
                        .await
                        .expect("invariant: duplex write succeeds");
                    answered += 1;
                }
            }
            let _ = browser_write.shutdown().await;
        });

        let driver_task = tokio::spawn(driver.run());

        let mut total_values = 0usize;
        let params = EvaluateParams {
            expression: "1 + 1".to_owned(),
            object_group: None,
            include_command_line_api: None,
            silent: Some(true),
            context_id: None,
            return_by_value: Some(true),
            generate_preview: None,
            user_gesture: None,
            await_promise: None,
            throw_on_side_effect: None,
            timeout: None,
            disable_breaks: None,
            repl_mode: None,
            allow_unsafe_eval_blocked_by_csp: None,
            unique_context_id: None,
            serialization_options: None,
        };
        for _ in 0..count {
            let answer = connection
                .send(Some(&session), &params, Duration::from_secs(5))
                .await
                .expect("invariant: in-memory command succeeds");
            total_values += usize::from(answer.result.value.is_some());
        }

        drop(connection);
        let _ = driver_task.await;
        browser.await.expect("invariant: mock browser task finishes");
        assert_eq!(total_values, count);
        total_values
    })
}

/// Delivers `events` CDP events on one session to `subscribers` concurrent
/// subscriptions and decodes shared typed params on each subscriber.
pub(crate) fn event_fanout(events: usize, subscribers: usize) -> usize {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("invariant: current-thread bench runtime starts");
    runtime.block_on(async move {
        let (client_read, mut browser_write) = tokio::io::duplex(256 * 1024);
        let (_browser_read, client_write) = tokio::io::duplex(4 * 1024);
        let (connection, driver) =
            Connection::new(client_read, client_write, CountedWork::default(), None);
        let session = SessionId(SESSION_ID.to_owned());

        let mut subs: Vec<_> = (0..subscribers)
            .map(|_| connection.subscribe(Some(&session)))
            .collect();

        let driver_task = tokio::spawn(driver.run());
        let writer = tokio::spawn(async move {
            let mut batch = Vec::with_capacity(16 * 1024);
            for index in 1..=events {
                let line = format!(
                    "{{\"method\":\"Runtime.executionContextDestroyed\",\"sessionId\":\"{SESSION_ID}\",\"params\":{{\"executionContextId\":{index},\"executionContextUniqueId\":\"ctx-{index}\"}}}}\0"
                );
                batch.extend_from_slice(line.as_bytes());
                if batch.len() >= 12 * 1024 {
                    browser_write
                        .write_all(&batch)
                        .await
                        .expect("invariant: duplex event write succeeds");
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                browser_write
                    .write_all(&batch)
                    .await
                    .expect("invariant: final duplex event write succeeds");
            }
            let _ = browser_write.shutdown().await;
        });

        let mut decoded_total = 0usize;
        let mut reader_tasks = Vec::with_capacity(subs.len());
        for mut sub in subs.drain(..) {
            reader_tasks.push(tokio::spawn(async move {
                let mut seen = 0usize;
                while let Some(event) = sub.next().await {
                    if event.read::<ExecutionContextDestroyedEvent>().is_some() {
                        seen += 1;
                    }
                }
                seen
            }));
        }

        writer.await.expect("invariant: event writer finishes");
        for task in reader_tasks {
            decoded_total += task.await.expect("invariant: subscriber finishes");
        }
        drop(connection);
        let _ = driver_task.await;
        assert_eq!(decoded_total, events * subscribers);
        decoded_total
    })
}
