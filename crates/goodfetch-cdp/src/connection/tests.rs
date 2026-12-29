use std::time::Duration;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_test_support::runtime;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::oneshot;

use super::{Connection, Driver, Ended, Request, SessionId, SubscriptionEnd};
use crate::failure::PartyText;
use crate::framing::{Framer, frame};
use crate::generated::browser::GetVersionParams;
use crate::generated::fetch;
use crate::generated::input::InsertTextParams;
use crate::{Failure, Refusal};

const TIMEOUT: Duration = Duration::from_secs(5);

/// The browser's end of an in-process pipe: what the client wrote, and a
/// way to answer.
struct Browser {
    stream: DuplexStream,
    framer: Framer,
}

impl Browser {
    async fn received(&mut self) -> Value {
        loop {
            if let Some(bytes) = self.framer.next_frame().unwrap() {
                return serde_json::from_slice(&bytes).unwrap();
            }
            let mut buffer = vec![0; 4096];
            let count = self.stream.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "the client closed its end");
            self.framer.push(&buffer[..count]);
        }
    }

    async fn send(&mut self, message: &Value) {
        self.stream.write_all(&frame(message)).await.unwrap();
    }
}

type Pipe = Driver<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>;

impl<R, W> Driver<R, W> {
    /// The driver, reading messages of at most `limit` bytes.
    /// Kept for its test: the framer holds a message past the real
    /// `MAX_FRAME` (256 MiB) before it drops it, too much for the Quick suite.
    fn with_frame_limit(mut self, limit: usize) -> Self {
        self.frame_limit = limit;
        self
    }

    /// The driver, letting each subscriber leave `quota` bytes untaken.
    /// Kept for its tests: the real `EVENT_BYTES` (64 MiB) is too much to
    /// send through the Quick suite.
    fn with_event_bytes(mut self, quota: usize) -> Self {
        self.event_bytes = quota;
        self
    }
}

fn connected() -> (Connection, Pipe, Browser) {
    let (client, browser) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, CountedWork::default(), None);
    (
        connection,
        driver,
        Browser {
            stream: browser,
            framer: Framer::default(),
        },
    )
}

fn version() -> Value {
    json!({
        "protocolVersion": "1.3",
        "product": "Chrome/156.0.8078.4",
        "revision": "@f842f52e",
        "userAgent": "Mozilla/5.0",
        "jsVersion": "15.6.75",
    })
}

/// C1's seam (ADR 0140): each command costs one encode straight into its
/// framed bytes, one send, and one decode of its answer straight into its
/// typed returns (or into a `Value` for a raw command).
#[test]
fn each_command_counts_its_encodes_and_one_send_on_the_work_it_was_given() {
    let work = CountedWork::default();
    let (client, browser) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
    let mut browser = Browser {
        stream: browser,
        framer: Framer::default(),
    };
    runtime().block_on(async {
        let client = async {
            for _ in 0..2 {
                connection
                    .send(None, &GetVersionParams {}, TIMEOUT)
                    .await
                    .unwrap();
            }
            connection
                .send_raw("Browser.getVersion", None, json!({}), TIMEOUT)
                .await
                .unwrap();
            drop(connection);
        };
        let answers = async {
            for _ in 0..3 {
                let command = browser.received().await;
                browser
                    .send(&json!({ "id": command["id"], "result": version() }))
                    .await;
            }
        };
        tokio::join!(driver.run(), client, answers);
    });

    assert_eq!(work.read(Row::CdpEncodes), 3);
    assert_eq!(work.read(Row::CdpSends), 3);
    assert_eq!(work.read(Row::CdpDecodes), 3);
}

/// C5's seam (ADR 0140): each `Fetch` command written and each `Fetch` event
/// read is one message of the interception's, and a command that answers a
/// paused request is one answer; no other domain's message counts.
#[test]
fn each_fetch_message_and_each_answer_to_a_paused_request_counts_on_the_work() {
    let work = CountedWork::default();
    let (client, browser) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
    let mut browser = Browser {
        stream: browser,
        framer: Framer::default(),
    };
    runtime().block_on(async {
        let client = async {
            connection
                .send(None, &fetch::EnableParams::default(), TIMEOUT)
                .await
                .unwrap();
            connection
                .send(None, &GetVersionParams {}, TIMEOUT)
                .await
                .unwrap();
            connection
                .send(
                    None,
                    &fetch::ContinueRequestParams {
                        request_id: "paused".to_owned(),
                        url: None,
                        method: None,
                        post_data: None,
                        headers: None,
                        intercept_response: None,
                    },
                    TIMEOUT,
                )
                .await
                .unwrap();
            drop(connection);
        };
        let answers = async {
            for answered in 0..3 {
                let command = browser.received().await;
                if answered == 2 {
                    // Read before the last answer, so before the client ends.
                    for method in ["Fetch.requestPaused", "Page.loadEventFired"] {
                        browser
                            .send(&json!({ "method": method, "params": {} }))
                            .await;
                    }
                }
                let result = if answered == 1 { version() } else { json!({}) };
                browser
                    .send(&json!({ "id": command["id"], "result": result }))
                    .await;
            }
        };
        tokio::join!(driver.run(), client, answers);
    });

    assert_eq!(
        (
            work.read(Row::InterceptedFetchMessages),
            work.read(Row::InterceptedAnswers)
        ),
        (3, 1)
    );
}

#[test]
fn a_command_is_answered_with_what_it_returns() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let (ended, (answer, sent)) = tokio::join!(driver.run(), async {
            let answered = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let sent = browser.received().await;
                    browser
                        .send(&json!({ "id": sent["id"], "result": version() }))
                        .await;
                    sent
                }
            );
            drop(connection);
            answered
        });
        assert_eq!(
            (
                sent["method"].clone(),
                answer.unwrap().product,
                sent.get("sessionId").cloned(),
                ended
            ),
            (
                json!("Browser.getVersion"),
                "Chrome/156.0.8078.4".to_owned(),
                None,
                Ended::Dropped
            )
        );
    });
}

/// An answer past the framing's limit fails its own command alone, and the
/// connection carries the next (finding 563-1: a body read past 256 MiB
/// ended the browser's whole connection).
#[test]
fn an_answer_past_the_framing_limit_fails_its_command_and_the_connection_goes_on() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let driver = driver.with_frame_limit(1024);
        let (ended, (large, next)) = tokio::join!(driver.run(), async {
            let answered = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let sent = browser.received().await;
                    let mut answer = version();
                    answer["product"] = json!("a".repeat(64 * 1024));
                    browser
                        .send(&json!({ "id": sent["id"], "result": answer }))
                        .await;
                }
            );
            let next = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let sent = browser.received().await;
                    browser
                        .send(&json!({ "id": sent["id"], "result": version() }))
                        .await;
                }
            );
            drop(connection);
            (answered.0, next.0)
        });
        assert_eq!(
            (large.err(), next.map(|version| version.product), ended),
            (
                Some(Failure::TooLarge {
                    method: std::borrow::Cow::Borrowed("Browser.getVersion")
                }),
                Ok("Chrome/156.0.8078.4".to_owned()),
                Ended::Dropped
            )
        );
    });
}

#[test]
fn a_refusal_and_a_closed_pipe_fail_the_commands_in_flight() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let session = SessionId("session-1".to_owned());
        let (ended, (refused, gone, ())) = tokio::join!(driver.run(), async {
            tokio::join!(
                connection.send(Some(&session), &GetVersionParams {}, TIMEOUT),
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let received = [browser.received().await, browser.received().await];
                    let of_the_session = received
                        .iter()
                        .find(|command| command["sessionId"] == "session-1")
                        .expect("the session's command reaches the browser");
                    browser
                        .send(&json!({
                            "id": of_the_session["id"],
                            "error": { "code": -32000, "message": "Target closed" },
                        }))
                        .await;
                    drop(browser);
                }
            )
        });
        assert!(
            matches!(refused, Err(Failure::Refused { .. })),
            "{refused:?}"
        );
        assert_eq!(
            (gone.err(), ended),
            (Some(Failure::Disconnected), Ended::Closed)
        );
    });
}

/// A command whose sender took its place in the queue before the browser
/// closed its end, and queued it only once the driver had stopped taking
/// commands, still fails. On a runtime of several threads the two steps of
/// a send are apart, and a driver that ends between them left that command,
/// and every one queued behind it, waiting for good (#2525).
#[test]
fn a_command_queued_as_the_connection_ends_still_fails() {
    runtime().block_on(async {
        let (connection, driver, browser) = connected();
        let (answer, answered) = oneshot::channel();
        let (ended, answered) = tokio::join!(driver.run(), async {
            let place = connection
                .requests
                .reserve()
                .await
                .expect("the driver takes commands");
            drop(browser);
            while !connection.requests.is_closed() {
                tokio::task::yield_now().await;
            }
            place.send(Request {
                id: 1,
                method: std::borrow::Cow::Borrowed("Browser.getVersion"),
                session: None,
                bytes: Vec::new(),
                answer,
                count_fetch: true,
            });
            tokio::time::timeout(HUNG, answered).await
        });
        assert_eq!(
            (ended, answered),
            (Ended::Closed, Ok(Ok(Err(Failure::Disconnected))))
        );
    });
}

#[test]
fn a_command_the_browser_never_answers_times_out() {
    runtime().block_on(async {
        let (connection, driver, _browser) = connected();
        let (_, answer) = tokio::join!(driver.run(), async {
            let answer = connection
                .send(None, &GetVersionParams {}, Duration::from_secs(30))
                .await;
            drop(connection);
            answer
        });
        assert_eq!(
            answer.err(),
            Some(Failure::TimedOut {
                method: std::borrow::Cow::Borrowed("Browser.getVersion")
            })
        );
    });
}

/// How long a test lets a call hang before it calls it hung: far past
/// every timeout the test gives.
const HUNG: Duration = Duration::from_secs(600);

/// A connection whose browser end reads only `room` bytes and then nothing
/// more, as a wedged browser stops reading its pipe, and that end.
fn wedged(room: usize) -> (Connection, Pipe, DuplexStream) {
    let (client, browser) = tokio::io::duplex(room);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, CountedWork::default(), None);
    (connection, driver, browser)
}

/// While the browser reads nothing, so the driver waits to write, each
/// command still ends at its timeout, however many wait behind it.
#[test]
fn a_command_ends_at_its_timeout_while_the_browser_reads_nothing() {
    runtime().block_on(async {
        let (connection, driver, browser) = wedged(64);
        let (_, answers) = tokio::join!(driver.run(), async {
            let mut answers = Vec::new();
            // More than the commands that may wait for the driver.
            for _ in 0..80 {
                answers.push(
                    tokio::time::timeout(
                        HUNG,
                        connection.send_raw(
                            "Browser.getVersion",
                            None,
                            json!({}),
                            Duration::from_secs(1),
                        ),
                    )
                    .await,
                );
            }
            drop((connection, browser));
            answers
        });
        let timed_out = answers
            .iter()
            .filter(|answer| {
                matches!(
                    answer,
                    Ok(Err(Failure::TimedOut {
                        method: std::borrow::Cow::Borrowed("Browser.getVersion")
                    }))
                )
            })
            .count();
        assert_eq!(timed_out, 80);
    });
}

/// While the browser reads nothing, a subscription still starts, and it
/// ends with the connection.
#[test]
fn a_subscription_starts_while_the_browser_reads_nothing() {
    runtime().block_on(async {
        let (connection, driver, browser) = wedged(64);
        let (_, ended) = tokio::join!(driver.run(), async {
            for _ in 0..2 {
                let _ = connection
                    .send_raw("Browser.getVersion", None, json!({}), TIMEOUT)
                    .await;
            }
            let mut subscription = connection.subscribe(None);
            drop((connection, browser));
            tokio::time::timeout(HUNG, subscription.next()).await
        });
        assert_eq!(ended, Ok(None));
    });
}

/// A subscription its holder never reads holds up no other answer of the
/// connection: past what it may hold, it ends, and the driver goes on.
#[test]
fn a_subscription_never_read_holds_up_no_answer() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let page = SessionId("page".to_owned());
        let (_, answer) = tokio::join!(driver.run(), async {
            let unread = connection.subscribe(Some(&page));
            let (answer, _) = tokio::join!(
                tokio::time::timeout(
                    HUNG,
                    connection.send(None, &GetVersionParams {}, TIMEOUT)
                ),
                tokio::time::timeout(HUNG, async {
                    let sent = browser.received().await;
                    for _ in 0..5_000 {
                        browser
                            .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "page" }))
                            .await;
                    }
                    browser
                        .send(&json!({ "id": sent["id"], "result": version() }))
                        .await;
                })
            );
            drop((connection, unread, browser));
            answer
        });
        assert_eq!(
            answer.ok().and_then(Result::ok).map(|version| version.product),
            Some("Chrome/156.0.8078.4".to_owned())
        );
    });
}

/// A command in flight on a target's session whose target the browser
/// detached, such as a page of a browser context disposed under it, fails
/// at once as the target gone, rather than at its timeout: the browser
/// never answers it.
#[test]
fn a_command_on_a_session_the_browser_detached_fails_at_once() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let page = SessionId("page".to_owned());
        let (_, failed) = tokio::join!(driver.run(), async {
            let (failed, ()) = tokio::join!(
                tokio::time::timeout(
                    TIMEOUT / 2,
                    connection.send(Some(&page), &GetVersionParams {}, TIMEOUT)
                ),
                async {
                    let _ = browser.received().await;
                    browser
                        .send(&json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": "page", "targetId": "target-1" } }))
                        .await;
                }
            );
            drop((connection, browser));
            failed
        });
        assert!(
            matches!(
                failed,
                Ok(Err(Failure::Refused {
                    method: std::borrow::Cow::Borrowed("Browser.getVersion"),
                    refusal: crate::Refusal::TargetGone,
                    ..
                }))
            ),
            "{failed:?}"
        );
    });
}

/// A target's session the browser detached, as when its page closed or its
/// browser context was disposed, ends that session's subscriptions at
/// once, while the connection and other sessions' subscriptions go on: its
/// target sends nothing more.
#[test]
fn a_session_the_browser_detached_ends_its_subscriptions() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let (page, other) = (
            SessionId("page".to_owned()),
            SessionId("other".to_owned()),
        );
        let (_, (ended, why, still)) = tokio::join!(driver.run(), async {
            let mut on_page = connection.subscribe(Some(&page));
            let mut on_other = connection.subscribe(Some(&other));
            browser
                .send(&json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": "page", "targetId": "target-1" } }))
                .await;
            browser
                .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "other" }))
                .await;
            let ended = tokio::time::timeout(TIMEOUT, on_page.next()).await;
            let still = on_other.next().await.map(|event| event.method.clone());
            let why = on_page.ended();
            drop((connection, browser));
            (ended, why, still)
        });
        assert_eq!(
            (ended, why, still),
            (
                Ok(None),
                Some(SubscriptionEnd::Detached),
                Some("Page.loadEventFired".to_owned())
            )
        );
    });
}

/// When a detach ends a session's subscription, the commands in flight on
/// that session already hold their failure: a holder that reads the end
/// as its target gone, not the connection's, waits on them for what ended
/// its call, such as a Limit that stopped the Run as it closed the
/// browser.
#[test]
fn a_detached_sessions_commands_fail_before_its_subscriptions_end() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let page = SessionId("page".to_owned());
        let (_, (ended, why, answered)) = tokio::join!(driver.run(), async {
            let mut on_page = connection.subscribe(Some(&page));
            let (ended, why, answered) = {
                let mut command = std::pin::pin!(connection.send(
                    Some(&page),
                    &GetVersionParams {},
                    TIMEOUT
                ));
                tokio::select! {
                    biased;
                    answered = &mut command => panic!("answered before it was sent: {answered:?}"),
                    _ = browser.received() => {}
                }
                browser
                    .send(&json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": "page", "targetId": "target-1" } }))
                    .await;
                let ended = tokio::time::timeout(TIMEOUT, on_page.next()).await;
                let why = on_page.ended();
                // Polled once, without the driver running in between.
                let answered = tokio::time::timeout(Duration::ZERO, &mut command).await;
                (ended, why, answered)
            };
            drop((connection, browser));
            (ended.map(|event| event.is_none()), why, answered)
        });
        assert!(
            matches!(
                (&ended, &why, &answered),
                (
                    Ok(true),
                    Some(SubscriptionEnd::Detached),
                    Ok(Err(Failure::Refused {
                        refusal: crate::Refusal::TargetGone,
                        ..
                    }))
                )
            ),
            "{ended:?} {why:?} {answered:?}"
        );
    });
}

/// A subscription whose holder fell `EVENTS` behind ends saying so, so its
/// holder knows the events it missed are lost, unlike one that ends with
/// the connection.
#[test]
fn a_subscription_that_fell_behind_says_its_events_were_lost() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let page = SessionId("page".to_owned());
        let (_, (behind, disconnected)) = tokio::join!(driver.run(), async {
            let mut behind = connection.subscribe(Some(&page));
            let mut on_browser = connection.subscribe(None);
            for _ in 0..5_000 {
                browser
                    .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "page" }))
                    .await;
            }
            browser
                .send(&json!({ "method": "Target.targetCreated", "params": {} }))
                .await;
            let _ = on_browser.next().await;
            while behind.next().await.is_some() {}
            drop((connection, browser));
            while on_browser.next().await.is_some() {}
            (behind.ended(), on_browser.ended())
        });
        assert_eq!(
            (behind, disconnected),
            (
                Some(SubscriptionEnd::FellBehind),
                Some(SubscriptionEnd::Disconnected)
            )
        );
    });
}

#[test]
fn events_reach_the_subscribers_of_their_session_only() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let page = SessionId("page".to_owned());
        let (_, methods) = tokio::join!(driver.run(), async {
            let mut on_page = connection.subscribe(Some(&page));
            let mut on_browser = connection.subscribe(None);
            browser
                .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "page" }))
                .await;
            browser
                .send(&json!({ "method": "Target.targetCreated", "params": {} }))
                .await;
            let methods = (
                on_page.next().await.unwrap().method.clone(),
                on_browser.next().await.unwrap().method.clone(),
            );
            drop(connection);
            methods
        });
        assert_eq!(
            methods,
            (
                "Page.loadEventFired".to_owned(),
                "Target.targetCreated".to_owned()
            )
        );
    });
}

/// Sends the name and fields of each span its subscriber sees open.
struct Opened(std::sync::mpsc::Sender<(String, String)>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Opened {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Fields(Vec<String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
        }
        let mut fields = Fields(Vec::new());
        attributes.record(&mut fields);
        let _ = self
            .0
            .send((attributes.metadata().name().to_owned(), fields.0.join(" ")));
    }
}

/// Each command is a span of its own, its method its one field, and never
/// its params (ADR 0132).
///
/// Covers: story:3-105
#[test]
fn each_command_is_a_span_that_records_its_method_alone() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let (opened, spans) = std::sync::mpsc::channel();
    let subscriber = tracing_subscriber::registry().with(Opened(opened));

    tracing::subscriber::with_default(subscriber, || {
        runtime().block_on(async {
            let (connection, driver, mut browser) = connected();
            tokio::join!(driver.run(), async {
                let _ = tokio::join!(
                    connection.send_raw(
                        "Input.insertText",
                        None,
                        json!({ "text": "hunter2" }),
                        TIMEOUT
                    ),
                    async {
                        let sent = browser.received().await;
                        browser
                            .send(&json!({ "id": sent["id"], "result": {} }))
                            .await;
                    }
                );
                drop(connection);
            });
        });
    });

    assert_eq!(
        spans.try_iter().collect::<Vec<_>>(),
        [(
            "cdp_command".to_owned(),
            "cdp.method=\"Input.insertText\"".to_owned()
        )]
    );
}

/// Sends the fields of each `warn` its subscriber sees.
struct Warned(std::sync::mpsc::Sender<String>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warned {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(Vec<String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut fields = Fields(Vec::new());
            event.record(&mut fields);
            let _ = self.0.send(fields.0.join(" "));
        }
    }
}

/// An event whose params do not read as its type's is logged at `warn`
/// with its method, so a wait that then times out has its cause logged.
#[test]
fn an_event_whose_params_do_not_read_is_logged_at_warn_with_its_method() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let (warned, warnings) = std::sync::mpsc::channel();
    let subscriber = tracing_subscriber::registry().with(Warned(warned));
    let event = super::Event::new("Page.loadEventFired", &json!({ "timestamp": "not a time" }));

    let read = tracing::subscriber::with_default(subscriber, || {
        event.read::<crate::generated::page::LoadEventFiredEvent>()
    });

    let warnings: Vec<String> = warnings.try_iter().collect();
    assert_eq!(
        (
            read.is_none(),
            warnings
                .iter()
                .filter(|warning| warning.contains("cdp.method=\"Page.loadEventFired\""))
                .count()
        ),
        (true, 1),
        "{warnings:?}"
    );
}

/// A frame's target detached on its page's session ends the frame's
/// subscriptions only: the page's own goes on, the detach included, so a
/// page whose out-of-process frame went is not read as gone.
#[test]
fn a_frame_detached_on_its_page_session_ends_only_the_frame_subscriptions() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let (page, frame) = (
            SessionId("page".to_owned()),
            SessionId("frame".to_owned()),
        );
        let (_, (frame_ended, why, on_page)) = tokio::join!(driver.run(), async {
            let mut on_page = connection.subscribe(Some(&page));
            let mut on_frame = connection.subscribe(Some(&frame));
            browser
                .send(&json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": "frame", "targetId": "frame-1" }, "sessionId": "page" }))
                .await;
            browser
                .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "page" }))
                .await;
            let frame_ended = tokio::time::timeout(TIMEOUT, on_frame.next()).await;
            let why = on_frame.ended();
            let mut seen = Vec::new();
            for _ in 0..2 {
                seen.push(on_page.next().await.map(|event| event.method.clone()));
            }
            let still_open = on_page.ended();
            drop((connection, browser));
            (frame_ended, why, (seen, still_open))
        });
        assert_eq!(
            (frame_ended, why, on_page),
            (
                Ok(None),
                Some(SubscriptionEnd::Detached),
                (
                    vec![
                        Some("Target.detachedFromTarget".to_owned()),
                        Some("Page.loadEventFired".to_owned())
                    ],
                    None
                )
            )
        );
    });
}

/// A connection, its driver and the browser's end, counting on `work`.
fn connected_on(work: &CountedWork) -> (Connection, Pipe, Browser) {
    let (client, browser) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
    (
        connection,
        driver,
        Browser {
            stream: browser,
            framer: Framer::default(),
        },
    )
}

/// C1's seam (ADR 0140): the driver hands an event to the readers of its
/// session alone, visiting no other session's.
#[test]
fn an_event_visits_the_readers_of_its_session_alone() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    let sessions = ["page", "frame", "worker"].map(|on| SessionId(on.to_owned()));
    runtime().block_on(async {
        let (_, method) = tokio::join!(driver.run(), async {
            let mut readers = sessions
                .each_ref()
                .map(|session| connection.subscribe(Some(session)));
            browser
                .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "frame" }))
                .await;
            let method = readers[1].next().await.map(|event| event.method.clone());
            drop((connection, browser));
            method
        });
        assert_eq!(method.as_deref(), Some("Page.loadEventFired"));
    });

    assert_eq!(work.read(Row::CdpEventVisits), 1);
}

/// C1's seam (ADR 0140): a command whose caller's timeout ended its wait
/// leaves the pending map, though the browser never answers it.
#[test]
fn a_command_whose_caller_timed_out_leaves_the_pending_map() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, answer) = tokio::join!(driver.run(), async {
            let (answer, _) = tokio::join!(
                connection.send_raw(
                    "Browser.getVersion",
                    None,
                    json!({}),
                    Duration::from_secs(1)
                ),
                browser.received(),
            );
            drop((connection, browser));
            answer
        });
        assert_eq!(
            answer.err(),
            Some(Failure::TimedOut {
                method: std::borrow::Cow::Borrowed("Browser.getVersion")
            })
        );
    });

    assert_eq!(work.read(Row::CdpPendingOrphans), 0);
}

/// C1's seam (ADR 0140): a command whose caller dropped its wait leaves the
/// pending map, though the browser never answers it.
#[test]
fn a_command_whose_caller_was_dropped_leaves_the_pending_map() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, received) = tokio::join!(driver.run(), async {
            let received = tokio::select! {
                answer = connection.send_raw("Browser.getVersion", None, json!({}), HUNG) => {
                    panic!("the browser answered nothing, yet the caller got {answer:?}")
                }
                command = browser.received() => command,
            };
            drop((connection, browser));
            received
        });
        assert_eq!(received["method"], "Browser.getVersion");
    });

    assert_eq!(work.read(Row::CdpPendingOrphans), 0);
}

/// The browser's answer to a command whose caller had gone is dropped: no
/// other command takes it, no reader sees it, and the connection goes on.
#[test]
fn an_answer_to_a_command_whose_caller_had_gone_is_dropped() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let (_, (late, next, unread)) = tokio::join!(driver.run(), async {
            let mut on_browser = connection.subscribe(None);
            let (late, command) = tokio::join!(
                connection.send_raw(
                    "Browser.getVersion",
                    None,
                    json!({}),
                    Duration::from_secs(1)
                ),
                browser.received(),
            );
            browser
                .send(&json!({ "id": command["id"], "result": { "late": true } }))
                .await;
            let (next, ()) = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let command = browser.received().await;
                    browser
                        .send(&json!({ "id": command["id"], "result": version() }))
                        .await;
                },
            );
            let unread = tokio::time::timeout(TIMEOUT, on_browser.next()).await;
            drop((connection, browser));
            (late, next, unread.is_err())
        });
        assert_eq!(
            (late.err(), next.map(|version| version.product), unread),
            (
                Some(Failure::TimedOut {
                    method: std::borrow::Cow::Borrowed("Browser.getVersion")
                }),
                Ok("Chrome/156.0.8078.4".to_owned()),
                true
            )
        );
    });
}

/// An event of the page's session, and its length as the browser's message.
fn page_event() -> (Value, usize) {
    let event = json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "page" });
    let length = serde_json::to_vec(&event).unwrap().len();
    (event, length)
}

/// Sends `events` on the page's session, then one on the browser's, and
/// waits for the driver to have handed that one on, so it has handed on
/// every event before.
async fn handed_on(browser: &mut Browser, connection: &Connection, events: &[Value]) {
    let mut on_browser = connection.subscribe(None);
    for event in events {
        browser.send(event).await;
    }
    browser
        .send(&json!({ "method": "Target.targetCreated", "params": {} }))
        .await;
    on_browser.next().await.unwrap();
}

/// The events a subscription holds, taken until it ends, and why it ended.
async fn held(subscription: &mut super::Subscription) -> (usize, Option<SubscriptionEnd>) {
    let mut count = 0;
    while tokio::time::timeout(Duration::from_millis(100), subscription.next())
        .await
        .ok()
        .flatten()
        .is_some()
    {
        count += 1;
    }
    (count, subscription.ended())
}

/// A reader that leaves events untaken holds no more bytes than its quota:
/// the event that would take it past its quota ends it, as one that fell
/// too many events behind, and the events it holds stay its to take.
#[test]
fn a_reader_that_leaves_events_untaken_holds_no_more_bytes_than_its_quota() {
    let (event, length) = page_event();
    let quota = 10 * length + length / 2;
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let driver = driver.with_event_bytes(quota);
        let page = SessionId("page".to_owned());
        let (_, (count, ended)) = tokio::join!(driver.run(), async {
            let mut untaken = connection.subscribe(Some(&page));
            handed_on(&mut browser, &connection, &vec![event; 100]).await;
            let held = held(&mut untaken).await;
            drop((connection, browser));
            held
        });
        assert!(count * length <= quota, "{count} events of {length} bytes");
        assert_eq!((count, ended), (10, Some(SubscriptionEnd::FellBehind)));
    });
}

/// An event larger than the quota alone reaches a reader that holds none,
/// so a reader that keeps up loses no event; a taken event no longer counts
/// against it, and one over the quota while it holds another ends it.
#[test]
fn an_event_over_the_quota_reaches_a_reader_that_holds_none() {
    let (event, length) = page_event();
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let driver = driver.with_event_bytes(length / 2);
        let page = SessionId("page".to_owned());
        let (_, (taken, held)) = tokio::join!(driver.run(), async {
            let mut reader = connection.subscribe(Some(&page));
            let mut taken = 0;
            for _ in 0..2 {
                browser.send(&event).await;
                taken += usize::from(reader.next().await.is_some());
            }
            handed_on(&mut browser, &connection, &[event.clone(), event.clone()]).await;
            let held = held(&mut reader).await;
            drop((connection, browser));
            (taken, held)
        });
        assert_eq!((taken, held), (2, (1, Some(SubscriptionEnd::FellBehind))));
    });
}

/// C1's seam (ADR 0140): the driver reads only what routes an event, so one
/// no reader of its session wants is not decoded past its envelope, and its
/// params are decoded once, from the browser's message, for all its readers.
#[test]
fn an_event_is_decoded_once_for_all_its_readers() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    let page = SessionId("page".to_owned());
    runtime().block_on(async {
        let (_, read) = tokio::join!(driver.run(), async {
            let mut readers = [
                connection.subscribe(Some(&page)),
                connection.subscribe(Some(&page)),
            ];
            browser
                .send(&json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 }, "sessionId": "frame" }))
                .await;
            browser.send(&page_event().0).await;
            let mut read = Vec::new();
            for reader in &mut readers {
                let event = reader.next().await.unwrap();
                read.push(
                    event
                        .read::<crate::generated::page::LoadEventFiredEvent>()
                        .map(|read| read.timestamp),
                );
            }
            drop((connection, browser));
            read
        });
        assert!(read.iter().all(Option::is_some), "{read:?}");
    });

    assert_eq!(work.read(Row::CdpEventDecodes), 1);
}

/// C1's seam (ADR 0140): an answer whose ID no command waits for is dropped
/// without decoding its result, while an answered command (result or refusal)
/// counts one decode on `Row::CdpDecodes`.
#[test]
fn an_unwaited_answer_is_dropped_without_decoding() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, refused) = tokio::join!(driver.run(), async {
            // Unwaited answer before any command was sent: dropped, 0 decodes.
            browser
                .send(&json!({ "id": 999, "result": version() }))
                .await;
            let (refused, ()) = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let command = browser.received().await;
                    browser
                        .send(&json!({
                            "id": command["id"],
                            "error": { "code": -32000, "message": "Target closed" },
                        }))
                        .await;
                }
            );
            drop((connection, browser));
            refused
        });
        assert!(matches!(
            refused,
            Err(Failure::Refused {
                refusal: Refusal::TargetGone,
                ..
            })
        ));
    });

    assert_eq!(work.read(Row::CdpEncodes), 1);
    assert_eq!(work.read(Row::CdpSends), 1);
    assert_eq!(work.read(Row::CdpDecodes), 1);
}

/// CDP error objects read `code` and `message` directly without allocating a
/// `serde_json::Value`: missing or non-matching fields fall back cleanly,
/// escaped strings unescape, and duplicate keys keep the last occurrence.
#[rstest]
#[case::empty_object("{}", 0, Refusal::Unrecognized)]
#[case::non_integer_code(r#"{"code":"bad","message":"Target closed"}"#, 0, Refusal::TargetGone)]
#[case::non_string_message(r#"{"code":-32000,"message":42}"#, -32000, Refusal::Unrecognized)]
#[case::escaped_message(
    r#"{"code":-32000,"message":"Target\u0020closed"}"#,
    -32000,
    Refusal::TargetGone
)]
#[case::duplicate_keys_keep_last(
    r#"{"code":-1,"code":-32000,"message":"first","message":"Target closed"}"#,
    -32000,
    Refusal::TargetGone
)]
#[case::extra_fields_skipped(
    r#"{"data":{"nested":[1,2]},"code":-32000,"message":"Execution context was destroyed."}"#,
    -32000,
    Refusal::ContextGone
)]
fn error_answers_parse_edge_cases_and_keep_last_duplicate_key(
    #[case] error_json: &str,
    #[case] expected_code: i64,
    #[case] expected_refusal: Refusal,
) {
    let (connection, driver, mut browser) = connected();
    runtime().block_on(async {
        let (_, outcome) = tokio::join!(driver.run(), async {
            let (outcome, ()) = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let command = browser.received().await;
                    let id = command["id"].as_u64().unwrap();
                    let mut raw = format!(r#"{{"id":{id},"error":{error_json}}}"#).into_bytes();
                    raw.push(0);
                    browser.stream.write_all(&raw).await.unwrap();
                }
            );
            drop((connection, browser));
            outcome
        });
        assert!(
            matches!(
                outcome,
                Err(Failure::Refused { code, refusal, .. })
                    if code == expected_code && refusal == expected_refusal
            ),
            "{outcome:?}"
        );
    });
}

/// An error answer arriving after its caller already dropped its wait is
/// dropped before decoding or counting `Row::CdpDecodes`.
#[test]
fn a_dropped_callers_error_answer_is_not_decoded() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        tokio::join!(driver.run(), async {
            for _ in 0..16 {
                let waiting = connection.start(None, &GetVersionParams {}, TIMEOUT);
                let command = browser.received().await;
                drop(waiting);
                browser
                    .send(&json!({
                        "id": command["id"],
                        "error": { "code": -32000, "message": "Target closed" },
                    }))
                    .await;
            }
            // Flush the driver with one live command so every prior error frame
            // has been read and dispatched before we assert counts.
            let (ok, ()) = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let command = browser.received().await;
                    browser
                        .send(&json!({ "id": command["id"], "result": version() }))
                        .await;
                }
            );
            ok.unwrap();
            drop((connection, browser));
        });
    });

    assert_eq!(work.read(Row::CdpEncodes), 17);
    assert_eq!(work.read(Row::CdpSends), 17);
    assert_eq!(work.read(Row::CdpDecodes), 1);
}

/// C1's seam (ADR 0140): a typed command's params serialize once straight
/// into the framed bytes and its answer decodes once straight into
/// `C::Returns`, with no intermediate `serde_json::Value`.
#[test]
fn a_typed_command_encodes_params_once_and_decodes_returns_once() {
    use crate::sync::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingParams {
        value: &'static str,
        serializes: Arc<AtomicUsize>,
    }

    impl serde::Serialize for CountingParams {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            #[derive(serde::Serialize)]
            struct Body<'a> {
                value: &'a str,
            }
            self.serializes.fetch_add(1, Ordering::Relaxed);
            Body { value: self.value }.serialize(serializer)
        }
    }

    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    struct TypedReturns {
        echoed: String,
    }

    impl crate::Command for CountingParams {
        const METHOD: &'static str = "Test.echo";
        type Returns = TypedReturns;
    }

    let work = CountedWork::default();
    let serializes = Arc::new(AtomicUsize::new(0));
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, answered) = tokio::join!(driver.run(), async {
            let params = CountingParams {
                value: "hello",
                serializes: Arc::clone(&serializes),
            };
            let session = SessionId("page".to_owned());
            let (answered, ()) =
                tokio::join!(connection.send(Some(&session), &params, TIMEOUT), async {
                    let command = browser.received().await;
                    assert_eq!(command["method"], "Test.echo");
                    assert_eq!(command["sessionId"], "page");
                    assert_eq!(command["params"], json!({ "value": "hello" }));
                    browser
                        .send(&json!({ "id": command["id"], "result": { "echoed": "hello" } }))
                        .await;
                });
            drop((connection, browser));
            answered
        });
        assert_eq!(
            answered,
            Ok(TypedReturns {
                echoed: "hello".to_owned()
            })
        );
    });

    assert_eq!(serializes.load(Ordering::Relaxed), 1);
    assert_eq!(work.read(Row::CdpEncodes), 1);
    assert_eq!(work.read(Row::CdpSends), 1);
    assert_eq!(work.read(Row::CdpDecodes), 1);
}

/// The browser's next message, which must come within a second.
async fn written(browser: &mut Browser) -> Value {
    tokio::time::timeout(Duration::from_secs(1), browser.received())
        .await
        .expect("the command is written without its answer being awaited")
}

/// A started command is written without its answer being awaited, in the
/// order started, and its answer comes back later, whatever the order the
/// browser answers in; each counts C1's encodes and send as a sent one does.
#[test]
fn a_started_command_is_written_before_its_answer_is_awaited() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, products) = tokio::join!(driver.run(), async {
            let first = connection.start(None, &GetVersionParams {}, TIMEOUT);
            let second = connection.start(None, &fetch::EnableParams::default(), TIMEOUT);
            let commands = [written(&mut browser).await, written(&mut browser).await];
            let methods = commands.each_ref().map(|command| command["method"].clone());
            assert_eq!(
                methods,
                ["Browser.getVersion", "Fetch.enable"].map(Value::from)
            );
            for command in commands.iter().rev() {
                let result = if command["method"] == "Fetch.enable" {
                    json!({})
                } else {
                    version()
                };
                browser
                    .send(&json!({ "id": command["id"], "result": result }))
                    .await;
            }
            let products = (first.await.unwrap().product, second.await);
            drop((connection, browser));
            products
        });
        assert_eq!(products.0, "Chrome/156.0.8078.4");
        products.1.unwrap();
    });

    assert_eq!(work.read(Row::CdpEncodes), 2);
    assert_eq!(work.read(Row::CdpSends), 2);
    assert_eq!(work.read(Row::CdpDecodes), 2);
}

/// A started command whose answer was dropped is still written, as nothing
/// takes it back, and leaves the commands in flight: its answer is dropped.
#[test]
fn a_started_command_is_written_though_its_answer_was_dropped() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, method) = tokio::join!(driver.run(), async {
            drop(connection.start(None, &GetVersionParams {}, TIMEOUT));
            let command = written(&mut browser).await;
            browser
                .send(&json!({ "id": command["id"], "result": version() }))
                .await;
            // The dropped one's answer goes to no later command.
            let (answer, ()) = tokio::join!(
                connection.send(None, &GetVersionParams {}, TIMEOUT),
                async {
                    let command = written(&mut browser).await;
                    browser
                        .send(&json!({ "id": command["id"], "result": version() }))
                        .await;
                }
            );
            answer.unwrap();
            drop((connection, browser));
            command["method"].clone()
        });
        assert_eq!(method, "Browser.getVersion");
    });

    assert_eq!(work.read(Row::CdpPendingOrphans), 0);
}

/// A command started while the connection's queue is full waits for its
/// place as its answer is awaited, and is then written and answered.
#[test]
fn a_command_started_on_a_full_queue_is_written_as_its_answer_is_awaited() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let started: Vec<_> = (0..=super::REQUESTS)
            .map(|_| connection.start(None, &GetVersionParams {}, TIMEOUT))
            .collect();
        let (_, answered) = tokio::join!(driver.run(), async {
            let answers = async {
                for _ in 0..=super::REQUESTS {
                    let command = written(&mut browser).await;
                    browser
                        .send(&json!({ "id": command["id"], "result": version() }))
                        .await;
                }
                browser
            };
            let (browser, answered) = tokio::join!(answers, async {
                let mut answered = 0;
                for answer in started {
                    answer.await.unwrap();
                    answered += 1;
                }
                answered
            });
            drop((connection, browser));
            answered
        });
        assert_eq!(answered, super::REQUESTS + 1);
    });

    assert_eq!(work.read(Row::CdpSends), 65);
}

/// Commands queued with `start_ordered` never overtake an earlier command on
/// the wire even when the 64-slot driver queue is full when the first call
/// starts (#4054).
#[test]
fn start_ordered_preserves_wire_order_when_queue_is_full() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    let tail_texts = runtime().block_on(async {
        // Fill all `REQUESTS` (64) queue slots while the driver is not running.
        let filled: Vec<_> = (0..super::REQUESTS)
            .map(|_| connection.start(None, &inserted("filled"), TIMEOUT))
            .collect();

        let (_, tail_texts) = tokio::join!(driver.run(), async {
            let producer = async {
                let first = connection
                    .start_ordered(None, &inserted("first"), TIMEOUT)
                    .await
                    .unwrap();
                let second = connection
                    .start_ordered(None, &inserted("second"), TIMEOUT)
                    .await
                    .unwrap();
                for answer in filled {
                    answer.await.unwrap();
                }
                first.await.unwrap();
                second.await.unwrap();
            };
            let consumer = async {
                let mut texts = Vec::new();
                for _ in 0..super::REQUESTS + 2 {
                    let command = written(&mut browser).await;
                    texts.push(command["params"]["text"].clone());
                    browser
                        .send(&json!({ "id": command["id"], "result": {} }))
                        .await;
                }
                texts
            };
            let ((), texts) = tokio::join!(producer, consumer);
            drop((connection, browser));
            texts
        });
        tail_texts
    });

    assert_eq!(tail_texts.len(), super::REQUESTS + 2);
    assert_eq!(
        &tail_texts[super::REQUESTS..],
        &[json!("first"), json!("second")]
    );
    assert_eq!(work.read(Row::CdpSends), (super::REQUESTS + 2) as u64);
}

/// `start_ordered_raw` queues raw JSON commands atomically in submission order,
/// keeps `Answer<Value>` decoupled so callers can poll or reap replies across
/// cancellation, and counts exactly one encode, send, and decode per command
/// (ADR 0140's C1).
#[test]
fn start_ordered_raw_queues_atomically_and_decodes_raw_value() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    let reply = runtime().block_on(async {
        // Fill all `REQUESTS` (64) queue slots while the driver is paused so a
        // dropped `start_ordered_raw` future cannot enter the driver queue.
        let filled: Vec<_> = (0..super::REQUESTS)
            .map(|_| connection.start(None, &inserted("filled"), TIMEOUT))
            .collect();
        {
            let blocked = connection.start_ordered_raw(
                "Target.createTarget",
                None,
                json!({ "url": "about:blank", "dropped": true }),
                TIMEOUT,
            );
            tokio::pin!(blocked);
            // Poll once while queue is full -> Pending; dropping leaves zero
            // bytes queued for this command.
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(blocked.as_mut().poll(&mut cx).is_pending());
        }

        let (_, reply) = tokio::join!(driver.run(), async {
            let producer = async {
                let mut answer = connection
                    .start_ordered_raw(
                        "Target.createTarget",
                        None,
                        json!({ "url": "about:blank" }),
                        TIMEOUT,
                    )
                    .await
                    .unwrap();
                for prior in filled {
                    prior.await.unwrap();
                }
                (&mut answer).await.unwrap()
            };
            let consumer = async {
                for _ in 0..super::REQUESTS {
                    let command = written(&mut browser).await;
                    assert_eq!(command["params"]["text"], json!("filled"));
                    browser
                        .send(&json!({ "id": command["id"], "result": {} }))
                        .await;
                }
                let raw_cmd = written(&mut browser).await;
                assert_eq!(raw_cmd["method"], json!("Target.createTarget"));
                assert_eq!(raw_cmd["params"], json!({ "url": "about:blank" }));
                browser
                    .send(&json!({ "id": raw_cmd["id"], "result": { "targetId": "T-RAW-1" } }))
                    .await;
            };
            let (reply, ()) = tokio::join!(producer, consumer);
            drop((connection, browser));
            reply
        });
        reply
    });

    assert_eq!(reply, json!({ "targetId": "T-RAW-1" }));
    assert_eq!(work.read(Row::CdpSends), (super::REQUESTS + 1) as u64);
    assert_eq!(work.read(Row::CdpDecodes), (super::REQUESTS + 1) as u64);
}

/// Text inserted, one command of a burst of them.
fn inserted(text: &str) -> InsertTextParams {
    InsertTextParams {
        text: text.to_owned(),
    }
}

/// A burst's commands are all written, in order, before any is answered; it
/// ends once each is answered, and each counts C1's encodes and send as one
/// sent alone does.
#[test]
fn a_burst_is_written_whole_before_its_first_answer() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    let texts = runtime().block_on(async {
        let burst = [inserted("a"), inserted("b"), inserted("c")];
        let (_, texts) = tokio::join!(driver.run(), async {
            let (sent, texts) = tokio::join!(connection.burst(None, &burst, TIMEOUT), async {
                let mut texts = Vec::new();
                let mut ids = Vec::new();
                for _ in &burst {
                    let command = written(&mut browser).await;
                    texts.push(command["params"]["text"].clone());
                    ids.push(command["id"].clone());
                }
                for id in ids {
                    browser.send(&json!({ "id": id, "result": {} })).await;
                }
                texts
            });
            sent.unwrap();
            drop((connection, browser));
            texts
        });
        texts
    });

    assert_eq!(texts, ["a", "b", "c"]);
    assert_eq!(work.read(Row::CdpEncodes), 3);
    assert_eq!(work.read(Row::CdpSends), 3);
    assert_eq!(work.read(Row::CdpDecodes), 3);
}

/// A burst ends with the first failure of its commands, though the others
/// succeed, and within its one timeout however many answers are late.
#[rstest]
#[case::a_command_the_browser_refuses(Some(1), Failure::Refused {
    method: std::borrow::Cow::Borrowed("Input.insertText"),
    refusal: Refusal::Unrecognized,
    code: -32000,
    message: PartyText::new("refused"),
})]
#[case::a_command_the_browser_never_answers(None, Failure::TimedOut {
    method: std::borrow::Cow::Borrowed("Input.insertText"),
})]
fn a_burst_fails_as_its_first_command_that_does(
    #[case] refused: Option<usize>,
    #[case] failure: Failure,
) {
    let (connection, driver, mut browser) = connected();
    let sent = runtime().block_on(async {
        let burst = [inserted("a"), inserted("b"), inserted("c")];
        let (_, sent) = tokio::join!(driver.run(), async {
            let timeout = Duration::from_millis(300);
            let (sent, ()) = tokio::join!(connection.burst(None, &burst, timeout), async {
                for index in 0..burst.len() {
                    let id = written(&mut browser).await["id"].clone();
                    if Some(index) == refused {
                        let error = json!({ "code": -32000, "message": "refused" });
                        browser.send(&json!({ "id": id, "error": error })).await;
                    } else if refused.is_some() {
                        browser.send(&json!({ "id": id, "result": {} })).await;
                    }
                }
            });
            drop((connection, browser));
            sent
        });
        sent
    });

    assert_eq!(sent, Err(failure));
}

/// A burst dropped once queued is written whole, as nothing takes it back;
/// one dropped while the queue has no room for all of it is not written at
/// all, so no part of it stands alone.
#[test]
fn a_dropped_burst_is_written_whole_or_not_at_all() {
    let (connection, driver, mut browser) = connected();
    let burst = [inserted("a"), inserted("b"), inserted("c")];
    let texts = runtime().block_on(async {
        // The driver does not run yet, so what is queued stays there: room
        // for two commands of the second burst's three is left.
        let queued = tokio::time::timeout(
            Duration::from_millis(50),
            connection.burst(None, &burst, TIMEOUT),
        );
        queued.await.unwrap_err();
        let filled: Vec<_> = (burst.len()..super::REQUESTS - 2)
            .map(|_| connection.start(None, &inserted("filled"), TIMEOUT))
            .collect();
        let unqueued = tokio::time::timeout(
            Duration::from_millis(50),
            connection.burst(None, &burst, TIMEOUT),
        );
        unqueued.await.unwrap_err();
        let last = connection.start(None, &inserted("last"), TIMEOUT);
        let (_, texts) = tokio::join!(driver.run(), async {
            let mut texts = Vec::new();
            while texts.last().is_none_or(|text| text != "last") {
                texts.push(written(&mut browser).await["params"]["text"].clone());
            }
            drop((filled, last, connection, browser));
            texts
        });
        texts
    });

    let filled = texts.len() - 4;
    assert_eq!(texts[..3], ["a", "b", "c"]);
    assert_eq!(texts[3..], [vec!["filled"; filled], vec!["last"]].concat());
    assert_eq!(texts.len(), super::REQUESTS - 1);
}

/// An event on `session`, sent by the browser.
fn on(session: &str, method: &str) -> Value {
    json!({ "method": method, "params": {}, "sessionId": session })
}

/// The detach of `gone`'s target, sent on `session`.
fn detach(gone: &str, session: &str) -> Value {
    json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": gone, "targetId": gone }, "sessionId": session })
}

/// The methods of the events a subscription takes until none comes for a
/// while, and why it ended, if it did.
async fn taken(subscription: &mut super::Subscription) -> (Vec<String>, Option<SubscriptionEnd>) {
    let mut methods = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(100), subscription.next()).await
    {
        methods.push(event.method.clone());
    }
    (methods, subscription.ended())
}

/// A subscription listed under more sessions takes their events in the one
/// order the browser sent them, and no other session's; the detach of a
/// session it was listed under after takes that listing out alone.
#[test]
fn a_subscription_listed_under_more_sessions_takes_their_events_in_order() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, taken) = tokio::join!(driver.run(), async {
            let mut reader = connection.subscribe(Some(&SessionId("page".to_owned())));
            reader
                .more_sessions()
                .add(Some(&SessionId("frame".to_owned())));
            for event in [
                on("frame", "Frame.first"),
                on("page", "Page.second"),
                on("worker", "Worker.unlisted"),
                detach("frame", "page"),
                on("frame", "Frame.afterItsDetach"),
                on("page", "Page.last"),
            ] {
                browser.send(&event).await;
            }
            let taken = taken(&mut reader).await;
            drop((connection, browser));
            taken
        });
        assert_eq!(
            taken,
            (
                [
                    "Frame.first",
                    "Page.second",
                    "Target.detachedFromTarget",
                    "Page.last"
                ]
                .map(str::to_owned)
                .to_vec(),
                None
            )
        );
    });

    assert_eq!(work.read(Row::CdpEventVisits), 4);
}

/// The detach of a subscription's first session ends it with every listing
/// under more sessions, and so does falling behind on any of them: no
/// listing keeps it open.
#[test]
fn a_subscription_ends_with_all_its_listings() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let (_, ends) = tokio::join!(driver.run(), async {
            let [mut detached, mut behind] = ["page", "other"].map(|first| {
                let subscription = connection.subscribe(Some(&SessionId(first.to_owned())));
                subscription
                    .more_sessions()
                    .add(Some(&SessionId(format!("{first}-frame"))));
                subscription
            });
            browser.send(&detach("page", "page")).await;
            browser.send(&on("page-frame", "Frame.afterItsPage")).await;
            for _ in 0..5_000 {
                browser.send(&on("other-frame", "Frame.untaken")).await;
            }
            let ends = (taken(&mut detached).await, held(&mut behind).await.1);
            drop((connection, browser));
            ends
        });
        assert_eq!(
            ends,
            (
                (Vec::new(), Some(SubscriptionEnd::Detached)),
                Some(SubscriptionEnd::FellBehind)
            )
        );
    });
}

/// A reader's handout hands each event on to the subscriptions of its
/// session that started before the connection took it in, though the
/// reader hands it on after; its visits are not the connection's.
#[test]
fn a_handout_hands_each_event_to_the_subscriptions_that_started_before_it() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    let page = SessionId("page".to_owned());
    runtime().block_on(async {
        let (_, (early, late, unlisted)) = tokio::join!(driver.run(), async {
            let (handout, mut handing) = connection.handout();
            let mut reader = connection.subscribe(Some(&page));
            let mut early = handout.subscribe(Some(&page));
            let mut unlisted = handout.subscribe(Some(&SessionId("frame".to_owned())));
            browser.send(&on("page", "Page.first")).await;
            let first = reader.next().await.unwrap();
            let mut late = handout.subscribe(Some(&page));
            browser.send(&on("page", "Page.second")).await;
            let second = reader.next().await.unwrap();
            for event in [first, second] {
                handing.hand(&event);
            }
            let taken = (
                taken(&mut early).await.0,
                taken(&mut late).await.0,
                taken(&mut unlisted).await.0,
            );
            drop((connection, browser));
            taken
        });
        assert_eq!(
            (early, late, unlisted),
            (
                vec!["Page.first".to_owned(), "Page.second".to_owned()],
                vec!["Page.second".to_owned()],
                Vec::<String>::new()
            )
        );
    });

    assert_eq!(work.read(Row::CdpEventVisits), 2);
}

/// A handing ends the subscriptions of a session its reader read the
/// detach of, saying so, and every other with its own end, as does one
/// that subscribes after.
#[test]
fn a_handing_ends_its_subscriptions_on_a_detach_and_with_its_end() {
    runtime().block_on(async {
        let (connection, _driver, _browser) = connected();
        let (handout, mut handing) = connection.handout();
        let [mut frame, mut page] =
            ["frame", "page"].map(|on| handout.subscribe(Some(&SessionId(on.to_owned()))));
        handing.detached(&SessionId("frame".to_owned()));
        let frame_end = taken(&mut frame).await;
        handing.end(SubscriptionEnd::Disconnected);
        let mut after = handout.subscribe(None);
        assert_eq!(
            (frame_end, taken(&mut page).await, taken(&mut after).await),
            (
                (Vec::new(), Some(SubscriptionEnd::Detached)),
                (Vec::new(), Some(SubscriptionEnd::Disconnected)),
                (Vec::new(), Some(SubscriptionEnd::Disconnected))
            )
        );
    });
}

/// A connection is closed once its driver ended, or was dropped without
/// running, and not before.
#[test]
fn a_connection_is_closed_once_its_driver_ended() {
    runtime().block_on(async {
        let (connection, driver, browser) = connected();
        let (_, (before, after)) = tokio::join!(driver.run(), async {
            let before = tokio::time::timeout(Duration::from_millis(50), connection.closed()).await;
            drop(browser);
            let after = tokio::time::timeout(TIMEOUT, connection.closed()).await;
            (before.is_ok(), (after.is_ok(), connection.is_closed()))
        });
        assert_eq!((before, after), (false, (true, true)));

        let (connection, driver, _browser) = connected();
        drop(driver);
        assert!(
            tokio::time::timeout(TIMEOUT, connection.closed())
                .await
                .is_ok()
        );
    });
}

/// Issue 2594: stopping a driver through `run_until` closes and drains its
/// requests channel so a send permit reserved beforehand still resolves as
/// `Failure::Disconnected` while `Connection` handles live.
#[test]
fn driver_run_until_drains_a_permit_reserved_before_stop() {
    runtime().block_on(async {
        let (connection, driver, _browser) = connected();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (_ended, result) = tokio::join!(
            driver.run_until(async {
                let _ = stop_rx.await;
            }),
            async {
                let permit = connection.requests.reserve().await.unwrap();
                let _ = stop_tx.send(());
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;

                let (answer, answered) = oneshot::channel();
                permit.send(Request {
                    id: 1,
                    method: std::borrow::Cow::Borrowed("Browser.getVersion"),
                    session: None,
                    bytes: Vec::new(),
                    answer,
                    count_fetch: true,
                });
                tokio::time::timeout(Duration::from_secs(1), answered).await
            }
        );
        assert!(
            matches!(result, Ok(Ok(Err(Failure::Disconnected)))),
            "expected Disconnected for reserved permit after run_until stop, got {result:?}"
        );
    });
}

/// A reader that waits for `trigger` and then panics, standing for a bug in
/// the browser's message reader.
struct PanickingReader {
    trigger: oneshot::Receiver<()>,
}

impl tokio::io::AsyncRead for PanickingReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        _buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match std::pin::Pin::new(&mut self.trigger).poll(context) {
            std::task::Poll::Ready(_) => panic!("browser reader bug"),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// When the browser's message reader unwinds on a panic, its clean-up still
/// runs: every pending command fails with `Disconnected`, every subscription
/// (including one still waiting in the joining list and any subscribed after)
/// ends with `Disconnected`, and the connection reports itself closed
/// (ADR 0148, #2429).
#[test]
fn a_driver_that_panics_ends_its_subscriptions_and_pending_commands() {
    runtime().block_on(async {
        let (trigger, triggered) = oneshot::channel();
        let (connection, driver) = Connection::new(
            PanickingReader { trigger: triggered },
            tokio::io::sink(),
            CountedWork::default(),
            None,
        );
        // Never taken in by any event: stays in `joining.list` until clean-up.
        let mut waiting = connection.subscribe(None);
        let pending = connection.start(None, &GetVersionParams {}, TIMEOUT);
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(driver.run());
        // Let the driver write the command into `pending` before it panics.
        tokio::task::yield_now().await;
        let _ = trigger.send(());
        let ended = tasks.join_next().await.unwrap();
        assert!(ended.unwrap_err().is_panic());

        let command = tokio::time::timeout(TIMEOUT, pending).await.unwrap();
        let subscription = tokio::time::timeout(TIMEOUT, taken(&mut waiting))
            .await
            .unwrap();
        let mut late = connection.subscribe(None);
        let late_ended = tokio::time::timeout(TIMEOUT, taken(&mut late))
            .await
            .unwrap();
        let closed = tokio::time::timeout(TIMEOUT, connection.closed())
            .await
            .is_ok();
        assert_eq!(
            (
                command,
                subscription,
                late_ended,
                closed,
                connection.is_closed()
            ),
            (
                Err(Failure::Disconnected),
                (Vec::new(), Some(SubscriptionEnd::Disconnected)),
                (Vec::new(), Some(SubscriptionEnd::Disconnected)),
                true,
                true,
            )
        );
    });
}

/// A handing dropped without calling `end` (as when its reader task unwinds)
/// ends every subscription it hands to and marks its handout ended.
#[test]
fn a_handing_dropped_without_end_ends_its_subscriptions() {
    runtime().block_on(async {
        let (connection, _driver, _browser) = connected();
        let (handout, handing) = connection.handout();
        let mut waiting = handout.subscribe(None);
        drop(handing);
        let ended = tokio::time::timeout(TIMEOUT, taken(&mut waiting))
            .await
            .unwrap();
        let mut late = handout.subscribe(None);
        let late_ended = tokio::time::timeout(TIMEOUT, taken(&mut late))
            .await
            .unwrap();
        assert_eq!(
            (ended, late_ended),
            (
                (Vec::new(), Some(SubscriptionEnd::Disconnected)),
                (Vec::new(), Some(SubscriptionEnd::Disconnected)),
            )
        );
    });
}

/// If a joining list's lock was interrupted by a panic, later readers panic
/// rather than reading past it, and dropping `Handing` during an unwind never
/// double-panics or aborts (ADR 0148, #2430).
#[test]
fn a_poisoned_joining_list_refuses_readers_and_handing_drop_on_unwind_does_not_abort() {
    runtime().block_on(async {
        let (connection, _driver, _browser) = connected();
        let (handout, handing) = connection.handout();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = super::readers::lock(&handout.joining);
            panic!("interrupted joining list");
        }));
        assert!(poisoned.is_err());

        // Later readers refuse to read past the interrupted lock.
        let later = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = handout.subscribe(None);
        }));
        assert!(later.is_err());

        // Dropping `Handing` while unwinding does not double-panic / abort.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _handing = handing;
            panic!("reader unwinds after joining poisoned");
        }));
        assert!(unwound.is_err());
    });
}

/// A CDP frame holding invalid UTF-8 inside an ignored member is rejected as
/// malformed JSON rather than dispatched as an event, while a valid frame
/// after it still reaches its subscriber.
#[test]
fn a_frame_with_non_utf8_in_an_ignored_member_is_dropped() {
    runtime().block_on(async {
        let (connection, driver, mut browser) = connected();
        let mut events = connection.subscribe(None);
        let client = async {
            let received = tokio::time::timeout(TIMEOUT, events.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(received.method, "Page.loadEventFired");
            drop(events);
            drop(connection);
        };
        let pipe = async {
            browser
                .stream
                .write_all(b"{\"method\":\"gr\",\"p\":\"\xff\",\"p\":{}}\0")
                .await
                .unwrap();
            browser
                .send(&json!({ "method": "Page.loadEventFired", "params": {} }))
                .await;
        };
        tokio::join!(driver.run(), client, pipe);
    });
}

/// A best-effort command (used by cancel-safe drop guards to release held
/// input) is written synchronously onto the pipe without ever entering the
/// driver's pending table, keeping `C1.pending_orphans` at zero even if the
/// browser never answers it.
#[test]
fn send_best_effort_writes_command_without_leaving_pending_orphans() {
    let work = CountedWork::default();
    let (connection, driver, mut browser) = connected_on(&work);
    runtime().block_on(async {
        let (_, method) = tokio::join!(driver.run(), async {
            assert!(connection.send_best_effort(None, &GetVersionParams {}));
            let command = written(&mut browser).await;
            drop((connection, browser));
            command["method"].clone()
        });
        assert_eq!(method, "Browser.getVersion");
    });

    assert_eq!(work.read(Row::CdpEncodes), 1);
    assert_eq!(work.read(Row::CdpSends), 1);
    assert_eq!(work.read(Row::CdpPendingOrphans), 0);
}

mod cdp_pipe {
    goodfetch_test_support::fuzz_replay!(crate::connection::fuzz_pipe, "fuzz/cdp_pipe");
}
