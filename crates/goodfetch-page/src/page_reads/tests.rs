//! Tests for per-frame isolated world caching and invalidation in [`Reads`].

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_counted_work::Row;
use goodfetch_protocol::page::functions::World;
use serde_json::{Value, json};

use crate::cdp::driver::replay::{self, Played};
use crate::cdp::{CdpPage, TargetSession};
use crate::live_run::{Served, played_page};
use crate::page_functions::{self, Returned};

use super::Reads;

/// Runs `work` beside `connection`, driving `played` with `browser` on each
/// incoming CDP command.
async fn drive<T>(
    played: &mut Played,
    connection: &mut Served,
    work: impl Future<Output = T>,
    browser: &mut FakeBrowser,
) -> T {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            outcome = &mut work => return outcome,
            () = &mut *connection => panic!("scripted page connection ended early"),
            command = played.command() => {
                let reply = browser.handle(&command);
                played.send(&[reply]).await;
            }
        }
    }
}

/// Minimal scripted browser tracking isolated world creations, walker
/// installations, and handle/context calls.
#[derive(Default)]
struct FakeBrowser {
    next_context: i64,
    next_walker: u64,
    next_guard: u64,
    created: Vec<(String, String)>,
    created_worlds: Vec<(String, String, String)>,
    called: Vec<(String, i64)>,
    walker_installs: Vec<(String, i64)>,
    walker_handles: BTreeMap<String, i64>,
    guard_installs: Vec<(String, i64)>,
    guard_handles: BTreeMap<String, i64>,
    handle_calls: Vec<(String, String, String)>,
    dropped_contexts: BTreeSet<i64>,
    dropped_objects: BTreeSet<String>,
    gone_sessions: BTreeSet<String>,
    empty_doc_eval: bool,
    runtime_enabled: bool,
    next_call_result: Option<Value>,
    rendered_html: Option<(String, String)>,
}

impl FakeBrowser {
    fn error_reply(command: &Value, session: &str, message: &str) -> Value {
        json!({
            "id": command["id"],
            "sessionId": session,
            "error": {
                "code": -32000,
                "message": message
            }
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "single scripted CDP command dispatcher for world-cache and guard-handle tests"
    )]
    fn handle(&mut self, command: &Value) -> Value {
        let method = command["method"].as_str().unwrap_or_default();
        let session = command["sessionId"].as_str().unwrap_or_default().to_owned();
        if self.gone_sessions.contains(&session) {
            return json!({
                "id": command["id"],
                "sessionId": session,
                "error": {
                    "code": -32001,
                    "message": "Session with given id not found."
                }
            });
        }
        match method {
            "Runtime.enable" => {
                self.runtime_enabled = true;
                replay::answer(command, json!({}))
            }
            "Page.createIsolatedWorld" => {
                self.next_context += 1;
                let frame = command["params"]["frameId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let world_name = command["params"]["worldName"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                self.created.push((session.clone(), frame.clone()));
                self.created_worlds.push((session, frame, world_name));
                replay::answer(command, json!({ "executionContextId": self.next_context }))
            }
            "Runtime.evaluate" => {
                let context = command["params"]["contextId"].as_i64().expect("contextId");
                self.guard_installs.push((session.clone(), context));
                if self.dropped_contexts.contains(&context) {
                    return Self::error_reply(
                        command,
                        &session,
                        "Cannot find context with specified id",
                    );
                }
                if self.empty_doc_eval && command["params"]["expression"] == json!("document") {
                    return replay::answer(command, json!({ "result": { "type": "undefined" } }));
                }
                self.next_guard += 1;
                let object_id = format!("guard-{}", self.next_guard);
                self.guard_handles.insert(object_id.clone(), context);
                replay::answer(
                    command,
                    json!({ "result": { "type": "object", "objectId": object_id } }),
                )
            }
            "DOM.describeNode" => replay::answer(
                command,
                json!({
                    "node": {
                        "nodeId": 2,
                        "backendNodeId": 2,
                        "nodeType": 9,
                        "nodeName": "#document",
                        "localName": "",
                        "nodeValue": ""
                    }
                }),
            ),
            "DOM.resolveNode" => replay::answer(
                command,
                json!({ "object": { "type": "object", "objectId": "main-doc-1" } }),
            ),
            "Runtime.releaseObject" => replay::answer(command, json!({})),
            "Runtime.callFunctionOn" => {
                if let Some(object_id) = command["params"]["objectId"].as_str() {
                    let function = command["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    self.handle_calls
                        .push((session.clone(), object_id.to_owned(), function));
                    if self.dropped_objects.contains(object_id) {
                        return Self::error_reply(
                            command,
                            &session,
                            "Could not find object with given id",
                        );
                    }
                    let context = self
                        .walker_handles
                        .get(object_id)
                        .or_else(|| self.guard_handles.get(object_id))
                        .copied();
                    if context.is_some_and(|ctx| self.dropped_contexts.contains(&ctx)) {
                        return Self::error_reply(
                            command,
                            &session,
                            "Cannot find context with specified id",
                        );
                    }
                    if let Some(reply) = self.next_call_result.take() {
                        return replay::answer(command, reply);
                    }
                    return replay::answer(
                        command,
                        json!({
                            "result": {
                                "type": "object",
                                "value": { "value": context.unwrap_or(0) }
                            }
                        }),
                    );
                }
                let context = command["params"]["executionContextId"]
                    .as_i64()
                    .expect("executionContextId");
                if command["params"]["returnByValue"] == json!(false) {
                    self.walker_installs.push((session.clone(), context));
                    if self.dropped_contexts.contains(&context) {
                        return Self::error_reply(
                            command,
                            &session,
                            "Cannot find context with specified id",
                        );
                    }
                    self.next_walker += 1;
                    let object_id = format!("walker-{}", self.next_walker);
                    self.walker_handles.insert(object_id.clone(), context);
                    return replay::answer(
                        command,
                        json!({ "result": { "type": "object", "objectId": object_id } }),
                    );
                }
                self.called.push((session.clone(), context));
                if self.dropped_contexts.contains(&context) {
                    Self::error_reply(command, &session, "Cannot find context with specified id")
                } else if let Some(reply) = self.next_call_result.take() {
                    replay::answer(command, reply)
                } else {
                    replay::answer(
                        command,
                        json!({ "result": { "type": "number", "value": context } }),
                    )
                }
            }
            "DOM.getDocument" => {
                let url = self
                    .rendered_html
                    .as_ref()
                    .map_or("https://example.test/", |(url, _)| url.as_str());
                replay::answer(
                    command,
                    json!({
                        "root": {
                            "nodeId": 1,
                            "backendNodeId": 1,
                            "nodeType": 9,
                            "nodeName": "#document",
                            "localName": "",
                            "nodeValue": "",
                            "documentURL": url,
                            "baseURL": url,
                        }
                    }),
                )
            }
            "DOM.getOuterHTML" => {
                let html = self
                    .rendered_html
                    .as_ref()
                    .map_or("<html></html>", |(_, html)| html.as_str());
                replay::answer(command, json!({ "outerHTML": html }))
            }
            _ => replay::answer(command, json!({})),
        }
    }
}

/// Builds a `Page.frameNavigated` event for `frame` on `session`.
fn frame_navigated(session: &str, frame: &str, url: &str) -> Value {
    json!({
        "method": "Page.frameNavigated",
        "sessionId": session,
        "params": {
            "frame": {
                "id": frame,
                "loaderId": url,
                "url": url,
                "domainAndRegistry": "",
                "securityOrigin": "http://192.0.2.1",
                "mimeType": "text/html",
                "adFrameStatus": { "adFrameType": "none" },
                "secureContextType": "InsecureScheme",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation"
        }
    })
}

/// Builds a `Page.navigatedWithinDocument` event for `frame` on `session`.
fn navigated_within_document(session: &str, frame: &str, url: &str) -> Value {
    json!({
        "method": "Page.navigatedWithinDocument",
        "sessionId": session,
        "params": {
            "frameId": frame,
            "url": url,
            "navigationType": "sameDocument"
        }
    })
}

/// Builds a `Page.frameDetached` event for `frame` on `session`.
fn frame_detached(session: &str, frame: &str) -> Value {
    json!({
        "method": "Page.frameDetached",
        "sessionId": session,
        "params": {
            "frameId": frame,
            "reason": "remove"
        }
    })
}

/// Builds a `Target.detachedFromTarget` event on `parent_session` for `child_session`.
fn detached_from_target(parent_session: &str, child_session: &str) -> Value {
    json!({
        "method": "Target.detachedFromTarget",
        "sessionId": parent_session,
        "params": {
            "sessionId": child_session
        }
    })
}

/// A read creates the frame's isolated world once per document, reuses it
/// for later reads in the same document, and makes it once more after a
/// cross-document `Page.frameNavigated`, never calling `Runtime.enable`.
#[test]
fn reads_reuse_world_in_document_and_recreate_after_cross_document_navigation() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let mut events = driver.events();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        let first = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 1;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("first read succeeds");
        let second = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 2;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("second read succeeds");

        assert_eq!(first, Some(json!(1)));
        assert_eq!(second, Some(json!(1)));
        assert_eq!(
            browser.created,
            vec![(replay::SESSION.to_owned(), replay::FRAME.to_owned())]
        );
        assert_eq!(
            browser.called,
            vec![
                (replay::SESSION.to_owned(), 1),
                (replay::SESSION.to_owned(), 1),
            ]
        );
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 1);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 0);
        assert_eq!(cdp.work().read(Row::PageReadCommands), 3);

        // Cross-document navigation drops the frame's world before handing on the event.
        played
            .send(&[frame_navigated(
                replay::SESSION,
                replay::FRAME,
                "http://192.0.2.1/second",
            )])
            .await;
        let received = drive(&mut played, &mut connection, events.next(), &mut browser).await;
        assert!(received.is_some(), "Page.frameNavigated delivered");

        let third = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 3;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("third read succeeds");
        let fourth = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 4;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("fourth read succeeds");

        assert_eq!(third, Some(json!(2)));
        assert_eq!(fourth, Some(json!(2)));
        assert_eq!(browser.created.len(), 2, "created: {:?}", browser.created);
        assert_eq!(
            browser.called,
            vec![
                (replay::SESSION.to_owned(), 1),
                (replay::SESSION.to_owned(), 1),
                (replay::SESSION.to_owned(), 2),
                (replay::SESSION.to_owned(), 2),
            ]
        );
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 2);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 0);
        assert!(
            !browser.runtime_enabled,
            "Runtime.enable must never be called"
        );

        drop((events, reads, cdp, driver, played));
        connection.await;
    });
}

/// A same-document navigation (`Page.navigatedWithinDocument`) keeps the
/// frame's world so the next read sends no `Page.createIsolatedWorld`.
#[test]
fn same_document_navigation_keeps_the_frames_world() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let mut events = driver.events();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        let first = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 1;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("first read succeeds");
        assert_eq!(first, Some(json!(1)));

        played
            .send(&[navigated_within_document(
                replay::SESSION,
                replay::FRAME,
                "http://192.0.2.1/first#section",
            )])
            .await;
        let received = drive(&mut played, &mut connection, events.next(), &mut browser).await;
        assert!(received.is_some(), "Page.navigatedWithinDocument delivered");

        let second = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 2;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("second read succeeds");

        assert_eq!(second, Some(json!(1)));
        assert_eq!(browser.created.len(), 1);
        assert_eq!(
            browser.called,
            vec![
                (replay::SESSION.to_owned(), 1),
                (replay::SESSION.to_owned(), 1),
            ]
        );

        drop((events, reads, cdp, driver, played));
        connection.await;
    });
}

/// When Chromium has dropped a kept context (`ContextGone`), the read makes
/// the world again and still answers, and later reads reuse the new context.
#[test]
fn dropped_context_recreates_the_world_and_still_answers() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        let first = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 1;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("first read succeeds");
        assert_eq!(first, Some(json!(1)));

        // Simulate Chromium dropping execution context 1 without a navigation event.
        browser.dropped_contexts.insert(1);

        let second = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 2;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("second read recreates world and answers");
        assert_eq!(second, Some(json!(2)));

        let third = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 3;}", Value::Null),
            &mut browser,
        )
        .await
        .expect("third read reuses recreated world");
        assert_eq!(third, Some(json!(2)));

        assert_eq!(browser.created.len(), 2);
        assert_eq!(
            browser.called,
            vec![
                (replay::SESSION.to_owned(), 1),
                (replay::SESSION.to_owned(), 1), // failed with ContextGone
                (replay::SESSION.to_owned(), 2), // retried in recreated world
                (replay::SESSION.to_owned(), 2), // reused on third read
            ]
        );
        // Recreating a dropped world within the same document counts as past the document's first.
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 2);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 1);

        drop((reads, cdp, driver, played));
        connection.await;
    });
}

/// Test harness bundling the played connection and scripted browser.
struct Harness {
    played: Played,
    connection: Served,
    browser: FakeBrowser,
}

impl Harness {
    fn new() -> (crate::cdp::driver::PageDriver, Self) {
        let (driver, played, connection) = played_page();
        (
            driver,
            Self {
                played,
                connection,
                browser: FakeBrowser::default(),
            },
        )
    }

    async fn read(&mut self, reads: &Reads, frame: &str) -> Option<Value> {
        drive(
            &mut self.played,
            &mut self.connection,
            reads.in_frame_typed::<_, Value>(frame, "function(){return 1;}", Value::Null),
            &mut self.browser,
        )
        .await
        .expect("read succeeds")
    }

    async fn eval_isolated(
        &mut self,
        cdp: &CdpPage,
        prepared: &page_functions::Prepared,
    ) -> Returned {
        let reads = Reads::of(cdp.clone());
        drive(
            &mut self.played,
            &mut self.connection,
            reads.evaluate(prepared, "page.evaluate"),
            &mut self.browser,
        )
        .await
        .expect("isolated evaluate succeeds")
    }

    async fn deliver(&mut self, event: Value, sub: &mut goodfetch_cdp::Subscription) {
        self.played.send(&[event]).await;
        assert!(
            drive(
                &mut self.played,
                &mut self.connection,
                sub.next(),
                &mut self.browser
            )
            .await
            .is_some()
        );
    }

    async fn finish(self) {
        drop(self.played);
        self.connection.await;
    }
}

/// Out-of-process frames each hold their own isolated world in the registry:
/// navigating or detaching one drops only its own world without touching the
/// main frame or sibling out-of-process frames.
#[test]
fn out_of_process_frames_each_hold_their_own_world_and_drop_independently() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut harness) = Harness::new();
        let mut page_events = driver.events();
        let first_child = driver.on_child(TargetSession("oopif-first".to_owned()));
        let second_child = driver.on_child(TargetSession("oopif-second".to_owned()));
        let mut first_child_events = first_child.events();

        let main_reads = Reads::of(CdpPage::of(&driver));
        let first_reads = Reads::of(CdpPage::of(&first_child));
        let second_reads = Reads::of(CdpPage::of(&second_child));

        // First read in each frame creates its own world: 1 (main), 2 (first), 3 (second).
        assert_eq!(
            harness.read(&main_reads, replay::FRAME).await,
            Some(json!(1))
        );
        assert_eq!(
            harness.read(&first_reads, "frame-first").await,
            Some(json!(2))
        );
        assert_eq!(
            harness.read(&second_reads, "frame-second").await,
            Some(json!(3))
        );
        assert_eq!(harness.browser.created.len(), 3);

        // Second read in each reuses its own world with no new creations.
        assert_eq!(
            harness.read(&main_reads, replay::FRAME).await,
            Some(json!(1))
        );
        assert_eq!(
            harness.read(&first_reads, "frame-first").await,
            Some(json!(2))
        );
        assert_eq!(
            harness.read(&second_reads, "frame-second").await,
            Some(json!(3))
        );
        assert_eq!(harness.browser.created.len(), 3);

        // Navigate first child: only it recreates its world (4); main (1) and second (3) stay.
        let nav = frame_navigated("oopif-first", "frame-first", "http://192.0.2.1/next");
        harness.deliver(nav, &mut first_child_events).await;
        assert_eq!(
            harness.read(&first_reads, "frame-first").await,
            Some(json!(4))
        );
        assert_eq!(
            harness.read(&main_reads, replay::FRAME).await,
            Some(json!(1))
        );
        assert_eq!(
            harness.read(&second_reads, "frame-second").await,
            Some(json!(3))
        );
        assert_eq!(harness.browser.created.len(), 4);

        // Detach second child target: only its entry is dropped; main (1) and first (4) stay.
        let detach = detached_from_target(replay::SESSION, "oopif-second");
        harness.deliver(detach, &mut page_events).await;
        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard("oopif-second", "frame-second", || async { Err(()) })
                .await,
            Err(())
        );
        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard(replay::SESSION, replay::FRAME, || async { Err(()) })
                .await,
            Ok((1, false))
        );
        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard("oopif-first", "frame-first", || async { Err(()) })
                .await,
            Ok((4, false))
        );

        drop((
            first_child_events,
            page_events,
            main_reads,
            first_reads,
            second_reads,
            first_child,
            second_child,
            driver,
        ));
        harness.finish().await;
    });
}

/// Detaching an in-process subframe (`Page.frameDetached`) drops only that
/// subframe's world while keeping the main frame's world intact.
#[test]
fn in_process_subframe_detach_drops_only_that_subframes_world() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let mut events = driver.events();
        let reads = Reads::of(CdpPage::of(&driver));
        let mut browser = FakeBrowser::default();

        assert_eq!(
            drive(
                &mut played,
                &mut connection,
                reads.in_frame_typed::<_, Value>(
                    replay::FRAME,
                    "function(){return 1;}",
                    Value::Null
                ),
                &mut browser,
            )
            .await
            .expect("main read"),
            Some(json!(1))
        );
        assert_eq!(
            drive(
                &mut played,
                &mut connection,
                reads.in_frame_typed::<_, Value>(
                    "subframe-1",
                    "function(){return 1;}",
                    Value::Null
                ),
                &mut browser,
            )
            .await
            .expect("subframe read"),
            Some(json!(2))
        );

        played
            .send(&[frame_detached(replay::SESSION, "subframe-1")])
            .await;
        assert!(
            drive(&mut played, &mut connection, events.next(), &mut browser)
                .await
                .is_some()
        );

        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard(replay::SESSION, "subframe-1", || async { Err(()) })
                .await,
            Err(())
        );
        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard(replay::SESSION, replay::FRAME, || async { Err(()) })
                .await,
            Ok((1, false))
        );
        // Main frame read still reuses context 1 with no new world creation.
        assert_eq!(
            drive(
                &mut played,
                &mut connection,
                reads.in_frame_typed::<_, Value>(
                    replay::FRAME,
                    "function(){return 2;}",
                    Value::Null
                ),
                &mut browser,
            )
            .await
            .expect("main read after subframe detach"),
            Some(json!(1))
        );
        assert_eq!(browser.created.len(), 2);

        drop((events, reads, driver, played));
        connection.await;
    });
}

/// When `call_in_world` hits `ContextGone` after a concurrent reader has
/// already refreshed the frame's world, `Reads::in_frame` reuses that
/// refreshed world without sending a redundant `Page.createIsolatedWorld`.
#[test]
fn context_gone_reuses_concurrently_refreshed_world_without_recreating() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        // Seed context 1 in `PageWorlds`, then drop it in the browser while
        // simulating a concurrent reader refreshing the cache with context 42
        // as soon as the stale `call_in_world(1)` is sent.
        assert_eq!(
            drive(
                &mut played,
                &mut connection,
                reads.in_frame_typed::<_, Value>(
                    replay::FRAME,
                    "function(){return 1;}",
                    Value::Null
                ),
                &mut browser,
            )
            .await
            .expect("initial read"),
            Some(json!(1))
        );
        browser.dropped_contexts.insert(1);
        let worlds = driver.worlds().clone();

        let outcome = {
            let read = reads.in_frame_typed::<_, Value>(
                replay::FRAME,
                "function(){return 2;}",
                Value::Null,
            );
            tokio::pin!(read);
            let mut refreshed = false;
            loop {
                tokio::select! {
                    biased;
                    outcome = &mut read => break outcome,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if !refreshed && command["method"] == "Runtime.callFunctionOn" {
                            // Concurrent reader navigated and cached context 42 before
                            // this read's `ContextGone` reply is processed.
                            worlds.frame_navigated(replay::SESSION, replay::FRAME);
                            let seeded = worlds
                                .get_or_create_guard(replay::SESSION, replay::FRAME, || async {
                                    Ok::<_, ()>(42)
                                })
                                .await;
                            assert_eq!(seeded, Ok((42, false)));
                            refreshed = true;
                        }
                        let reply = browser.handle(&command);
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        assert_eq!(
            outcome.expect("retry uses refreshed world"),
            Some(json!(42))
        );
        assert_eq!(
            browser.created.len(),
            1,
            "must not send a redundant Page.createIsolatedWorld: {:?}",
            browser.created
        );
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 1);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 0);
        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard(replay::SESSION, replay::FRAME, || async { Err(()) })
                .await,
            Ok((42, false))
        );

        drop((reads, cdp, driver, played));
        connection.await;
    });
}

/// When the retry attempt in `Reads::in_frame` also hits `ContextGone`, the
/// newly created dead context is forgotten rather than left cached.
#[test]
fn context_gone_on_retry_forgets_newly_created_world() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let reads = Reads::of(CdpPage::of(&driver));
        let mut browser = FakeBrowser::default();

        // First read caches context 1.
        assert_eq!(
            drive(
                &mut played,
                &mut connection,
                reads.in_frame_typed::<_, Value>(
                    replay::FRAME,
                    "function(){return 1;}",
                    Value::Null
                ),
                &mut browser,
            )
            .await
            .expect("initial read"),
            Some(json!(1))
        );

        // Drop both context 1 (kept) and context 2 (recreated on retry).
        browser.dropped_contexts.insert(1);
        browser.dropped_contexts.insert(2);

        let err = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, Value>(replay::FRAME, "function(){return 2;}", Value::Null),
            &mut browser,
        )
        .await
        .expect_err("retry ContextGone should propagate");
        assert!(err.context_gone());
        assert_eq!(
            driver
                .worlds()
                .get_or_create_guard(replay::SESSION, replay::FRAME, || async { Err(()) })
                .await,
            Err(()),
            "dead retry context must not remain cached in PageWorlds"
        );

        drop((reads, driver, played));
        connection.await;
    });
}

/// Isolated-world page functions create `"goodfetch-page-functions"` once per
/// frame and document, install the result walker once per context, invoke it
/// by remote-object handle on every subsequent call (without resending
/// `walk.js`), keep both across same-document navigations, and drop both on
/// cross-document `Page.frameNavigated` without enabling `Runtime`.
#[test]
fn isolated_evaluate_reuses_world_and_walker_handle_per_document() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut harness) = Harness::new();
        let mut events = driver.events();
        let cdp = CdpPage::of(&driver);
        let prepared = page_functions::prepare("() => 1", None, World::Isolated);

        let first = harness.eval_isolated(&cdp, &prepared).await;
        let second = harness.eval_isolated(&cdp, &prepared).await;
        assert!(matches!(first, Returned::Walked(v) if v == json!({ "value": 1 })));
        assert!(matches!(second, Returned::Walked(v) if v == json!({ "value": 1 })));
        assert_eq!(harness.browser.created_worlds.len(), 1);
        assert_eq!(
            harness.browser.created_worlds[0].2,
            "goodfetch-page-functions"
        );
        assert_eq!(
            harness.browser.walker_installs,
            vec![(replay::SESSION.to_owned(), 1)]
        );
        assert_eq!(harness.browser.handle_calls.len(), 2);
        assert!(harness.browser.handle_calls.iter().all(
            |(_, handle, body)| handle == "walker-1" && !body.contains("async function walk(")
        ));
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 1);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 0);

        // Same-document navigation preserves both the world and walker handle.
        let same_doc = navigated_within_document(
            replay::SESSION,
            replay::FRAME,
            "http://192.0.2.1/first#hash",
        );
        harness.deliver(same_doc, &mut events).await;
        let third = harness.eval_isolated(&cdp, &prepared).await;
        assert!(matches!(third, Returned::Walked(v) if v == json!({ "value": 1 })));
        assert_eq!(harness.browser.created_worlds.len(), 1);
        assert_eq!(harness.browser.walker_installs.len(), 1);
        assert_eq!(harness.browser.handle_calls.len(), 3);

        // Cross-document navigation drops both context and walker so the next
        // document (including a reused page's new document) starts clean.
        let cross_doc = frame_navigated(replay::SESSION, replay::FRAME, "http://192.0.2.1/second");
        harness.deliver(cross_doc, &mut events).await;
        let fourth = harness.eval_isolated(&cdp, &prepared).await;
        let fifth = harness.eval_isolated(&cdp, &prepared).await;
        assert!(matches!(fourth, Returned::Walked(v) if v == json!({ "value": 2 })));
        assert!(matches!(fifth, Returned::Walked(v) if v == json!({ "value": 2 })));
        assert_eq!(harness.browser.created_worlds.len(), 2);
        assert_eq!(harness.browser.walker_installs.len(), 2);
        assert_eq!(harness.browser.handle_calls[3].1, "walker-2");
        assert_eq!(harness.browser.handle_calls[4].1, "walker-2");
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 2);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 0);
        assert!(!harness.browser.runtime_enabled);

        drop((events, cdp, driver));
        harness.finish().await;
    });
}

/// When Chromium drops the kept page-functions context (`ContextGone`),
/// isolated `evaluate` forgets both context and walker, recreates the world
/// and reinstalls the walker once, and still answers; later calls reuse the
/// recreated handle.
#[test]
fn isolated_evaluate_recovers_from_dropped_context_and_reuses_new_walker() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        let prepared = page_functions::prepare("() => 1", None, World::Isolated);
        let first = drive(
            &mut played,
            &mut connection,
            reads.evaluate(&prepared, "page.evaluate"),
            &mut browser,
        )
        .await
        .expect("first evaluate");
        assert!(matches!(first, Returned::Walked(v) if v == json!({ "value": 1 })));

        browser.dropped_contexts.insert(1);

        let second = drive(
            &mut played,
            &mut connection,
            reads.evaluate(&prepared, "page.evaluate"),
            &mut browser,
        )
        .await
        .expect("recovers after ContextGone");
        let third = drive(
            &mut played,
            &mut connection,
            reads.evaluate(&prepared, "page.evaluate"),
            &mut browser,
        )
        .await
        .expect("reuses recreated walker");

        assert!(matches!(second, Returned::Walked(v) if v == json!({ "value": 2 })));
        assert!(matches!(third, Returned::Walked(v) if v == json!({ "value": 2 })));
        assert_eq!(browser.created_worlds.len(), 2);
        assert_eq!(browser.walker_installs.len(), 2);
        assert_eq!(cdp.work().read(Row::PageReadDocumentWorlds), 2);
        assert_eq!(cdp.work().read(Row::PageReadWorldCreations), 1);

        drop((reads, cdp, driver, played));
        connection.await;
    });
}

/// When V8 drops a remote-object walker handle while its execution context
/// still exists (`"Could not find object with given id"`), isolated
/// `evaluate` classifies it as `ContextGone`, forgets the stale walker
/// handle instead of poisoning `PageWorlds`, reinstalls the walker, and
/// succeeds on retry.
#[test]
fn isolated_evaluate_recovers_from_stale_walker_handle_and_reuses_reinstalled() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        let prepared = page_functions::prepare("() => 1", None, World::Isolated);
        let first = drive(
            &mut played,
            &mut connection,
            reads.evaluate(&prepared, "page.evaluate"),
            &mut browser,
        )
        .await
        .expect("first evaluate");
        assert!(matches!(first, Returned::Walked(v) if v == json!({ "value": 1 })));
        assert_eq!(browser.handle_calls[0].1, "walker-1");

        // Drop only the remote object handle, leaving execution context 1 alive.
        browser.dropped_objects.insert("walker-1".to_owned());

        let second = drive(
            &mut played,
            &mut connection,
            reads.evaluate(&prepared, "page.evaluate"),
            &mut browser,
        )
        .await
        .expect("recovers after stale walker objectId");
        let third = drive(
            &mut played,
            &mut connection,
            reads.evaluate(&prepared, "page.evaluate"),
            &mut browser,
        )
        .await
        .expect("reuses reinstalled walker");

        assert!(matches!(second, Returned::Walked(v) if v == json!({ "value": 2 })));
        assert!(matches!(third, Returned::Walked(v) if v == json!({ "value": 2 })));
        assert_eq!(browser.created_worlds.len(), 2);
        assert_eq!(browser.walker_installs.len(), 2);
        assert_eq!(
            browser
                .handle_calls
                .iter()
                .map(|(_, handle, _)| handle.as_str())
                .collect::<Vec<_>>(),
            vec!["walker-1", "walker-1", "walker-2", "walker-2"]
        );

        drop((reads, cdp, driver, played));
        connection.await;
    });
}

/// Guard bundle evaluation runs once per document via `Runtime.evaluate`
/// (`returnByValue: false`), subsequent checks invoke it by `objectId` with
/// zero `C3.script_sends`, and after a cross-document `Page.frameNavigated`
/// it is evaluated exactly once more without enabling `Runtime` (ADR 0140's
/// C3, #1893).
#[test]
fn guard_bundle_evaluates_once_per_document_and_once_more_after_navigation() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        let installer = "(() => ({ check(a) { return a; } }))()";
        let stub = "function(arg){return this.check(arg)}";

        let first: Option<Value> = drive(
            &mut played,
            &mut connection,
            reads.call_guard(
                installer,
                stub,
                &json!({ "action": "attached" }),
                "locator.wait_for",
            ),
            &mut browser,
        )
        .await
        .expect("first guard call");
        let second: Option<Value> = drive(
            &mut played,
            &mut connection,
            reads.call_guard(
                installer,
                stub,
                &json!({ "action": "attached" }),
                "locator.wait_for",
            ),
            &mut browser,
        )
        .await
        .expect("second guard call reuses bundle");

        assert_eq!(first, Some(json!({ "value": 1 })));
        assert_eq!(second, Some(json!({ "value": 1 })));
        assert_eq!(browser.guard_installs.len(), 1);
        assert_eq!(cdp.work().read(Row::ActionScriptSends), 0);
        assert!(!browser.runtime_enabled);

        // Cross-document navigation drops the guard world and its handle.
        let nav = frame_navigated(replay::SESSION, replay::FRAME, "http://192.0.2.1/next");
        played.send(&[nav]).await;
        drive(
            &mut played,
            &mut connection,
            driver.after_events(async {}),
            &mut browser,
        )
        .await;

        let third: Option<Value> = drive(
            &mut played,
            &mut connection,
            reads.call_guard(
                installer,
                stub,
                &json!({ "action": "attached" }),
                "locator.wait_for",
            ),
            &mut browser,
        )
        .await
        .expect("first guard call in next document");
        let fourth: Option<Value> = drive(
            &mut played,
            &mut connection,
            reads.call_guard(
                installer,
                stub,
                &json!({ "action": "attached" }),
                "locator.wait_for",
            ),
            &mut browser,
        )
        .await
        .expect("second guard call in next document");

        assert_eq!(third, Some(json!({ "value": 2 })));
        assert_eq!(fourth, Some(json!({ "value": 2 })));
        assert_eq!(browser.guard_installs.len(), 2);
        assert_eq!(cdp.work().read(Row::ActionScriptSends), 0);
        assert_eq!(
            browser
                .handle_calls
                .iter()
                .map(|(_, handle, _)| handle.as_str())
                .collect::<Vec<_>>(),
            vec!["guard-1", "guard-1", "guard-2", "guard-2"]
        );

        drop((reads, cdp, driver, played));
        connection.await;
    });
}

/// Typed page reads (`in_frame_typed`, `in_page_typed`, `in_page_if_readable`)
/// decode `result.value` straight from the CDP frame's bytes into the caller's
/// type with one encode and one decode per CDP command, turning type
/// mismatches into `is_unreadable()` on `in_frame_typed` and `Ok(None)` on
/// `in_page_if_readable` (ADR 0140's C1, #2071).
#[test]
fn typed_page_reads_decode_once_and_classify_unreadable_shapes() {
    use goodfetch_engine::sync::{AtomicU64, Ordering};

    static DECODES: AtomicU64 = AtomicU64::new(0);
    struct CountedNumber(i64);
    impl<'de> serde::Deserialize<'de> for CountedNumber {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            DECODES.fetch_add(1, Ordering::Relaxed);
            i64::deserialize(deserializer).map(Self)
        }
    }

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        // First read creates the guard world and decodes the i64 directly once.
        DECODES.store(0, Ordering::Relaxed);
        let number: Option<CountedNumber> = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed(replay::FRAME, "function(){return 1;}", ()),
            &mut browser,
        )
        .await
        .expect("typed i64 read succeeds");
        assert_eq!(number.map(|n| n.0), Some(1));
        assert_eq!(DECODES.load(Ordering::Relaxed), 1);

        // Mismatched shape returns `is_unreadable()` on `in_frame_typed`.
        let err = drive(
            &mut played,
            &mut connection,
            reads.in_frame_typed::<_, String>(replay::FRAME, "function(){return 1;}", ()),
            &mut browser,
        )
        .await
        .expect_err("number does not decode as String");
        assert!(err.is_unreadable());

        // `in_page_if_readable` maps a mismatched shape to `Ok(None)`.
        let optional: Option<String> = drive(
            &mut played,
            &mut connection,
            reads.in_page_if_readable("function(){return 1;}", (), "page.read"),
            &mut browser,
        )
        .await
        .expect("best-effort typed read turns unreadable shape into None");
        assert_eq!(optional, None);

        // `in_page_typed` propagates a mismatched shape as an internal error.
        let strict = drive(
            &mut played,
            &mut connection,
            reads.in_page_typed::<_, String>("function(){return 1;}", (), "page.read"),
            &mut browser,
        )
        .await
        .expect_err("strict typed read fails on mismatched shape");
        assert_eq!(strict.code(), "internal_error");

        // 1 world creation + 4 callFunctionOn commands = 5 commands, each
        // encoded once, sent once, and decoded once.
        assert_eq!(browser.created.len(), 1);
        assert_eq!(browser.called.len(), 4);
        assert_eq!(cdp.work().read(Row::PageReadCommands), 5);
        assert_eq!(cdp.work().read(Row::CdpEncodes), 5);
        assert_eq!(cdp.work().read(Row::CdpSends), 5);
        assert_eq!(cdp.work().read(Row::CdpDecodes), 5);

        drop((reads, cdp, driver, played));
        connection.await;
    });
}

/// Builds a `Runtime.callFunctionOn` reply that populates both `result.value`
/// and `exceptionDetails`, as Chromium does for thrown primitives and rejected
/// promises.
fn exception_reply(id: i64, text: &str, value_type: &str, value: &Value) -> Value {
    json!({
        "result": { "type": value_type, "value": value },
        "exceptionDetails": {
            "exceptionId": id,
            "text": text,
            "lineNumber": 0,
            "columnNumber": 0,
        }
    })
}

/// Thrown primitives (`throw "boom"`) and rejected promises
/// (`Promise.reject({ code: 42 })`) arrive with BOTH `result.value` and
/// `exceptionDetails`. Typed calls inspect `exceptionDetails` before decoding
/// `result.value` into `R`, so `in_frame_typed` answers `Ok(None)` and
/// `Turn::call_if_readable` / `Turn::call_guard` / `PageDriver::call_in_typed`
/// surface the `Thrown` error text instead of `Failure::Unreadable`.
#[test]
fn typed_reads_preserve_thrown_exceptions_for_primitives_and_rejected_promises() {
    use super::Turn;
    use crate::errors::Unanswered;
    use crate::gesture_order::GestureOrder;

    let assert_failed_with = |err: Unanswered, expected: &str| match err {
        Unanswered::Failed(call_err) => assert!(
            call_err.message().contains(expected),
            "expected `{expected}` in `{}`",
            call_err.message()
        ),
        Unanswered::WorldGone => panic!("expected Failed(`{expected}`), got WorldGone"),
    };
    let thrown_string = || exception_reply(1, "Uncaught boom", "string", &json!("boom"));
    let rejected_promise = || {
        exception_reply(
            2,
            "Uncaught (in promise) timeout",
            "object",
            &json!({ "code": 42 }),
        )
    };

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();

        for reply in [thrown_string(), rejected_promise()] {
            browser.next_call_result = Some(reply);
            let answer: Option<i64> = drive(
                &mut played,
                &mut connection,
                reads.in_frame_typed(replay::FRAME, "function(){throw 'boom';}", ()),
                &mut browser,
            )
            .await
            .expect("thrown exception answers None, not Unreadable");
            assert_eq!(answer, None);
        }

        let (mut order, _asks) = GestureOrder::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        order.ask(tx);
        let granted = rx.await.expect("gesture turn granted");
        let mut turn = Turn::granted(
            cdp.clone(),
            driver.worlds().clone(),
            "locator.click",
            granted,
        );

        for (reply, expected) in [
            (thrown_string(), "Uncaught boom"),
            (rejected_promise(), "Uncaught (in promise) timeout"),
        ] {
            browser.next_call_result = Some(reply);
            let err = drive(
                &mut played,
                &mut connection,
                turn.call_if_readable::<_, i64>("function(){throw 'boom';}", &()),
                &mut browser,
            )
            .await
            .expect_err("call_if_readable must not swallow thrown exception");
            assert_failed_with(err, expected);
        }

        browser.next_call_result = Some(thrown_string());
        let err = drive(
            &mut played,
            &mut connection,
            turn.call_guard::<_, i64>(
                "(() => ({ check() { throw 'boom'; } }))()",
                "function(arg){return this.check(arg)}",
                &(),
                false,
            ),
            &mut browser,
        )
        .await
        .expect_err("call_guard preserves thrown primitive text");
        assert_failed_with(err, "Uncaught boom");

        browser.next_call_result = Some(rejected_promise());
        let err = drive(
            &mut played,
            &mut connection,
            driver.call_in_typed::<_, i64>(
                &TargetSession(replay::SESSION.to_owned()),
                1,
                "function(){return Promise.reject();}",
                &(),
            ),
            &mut browser,
        )
        .await
        .expect_err("call_in_typed preserves rejected promise text");
        assert_failed_with(err, "Uncaught (in promise) timeout");

        drop((turn, reads, cdp, driver, played));
        connection.await;
    });
}

/// Proof for #3250 AC #1: reading a rendered browser page through
/// `page_reads::document` (the shared entry point for `page.formats` and Hook
/// `page.body`) refuses a rendered DOM larger than `network.max_body_size`
/// with `response_limit_exceeded` naming `network.max_body_size` under
/// `crawl.analysis.budget_scope: all_bodies`, while the same rendered DOM
/// succeeds under `waiting`.
#[test]
fn rendered_document_obeys_max_body_size_under_all_bodies_and_succeeds_under_waiting() {
    use goodfetch_engine::home::Home;
    use goodfetch_engine::settings::{Opening, Settings, SettingsFiles};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::response_limits::{NETWORK_MAX_BODY_SIZE, RESPONSE_LIMIT_EXCEEDED};
    use goodfetch_test_support::TestEnv;

    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let files = SettingsFiles::of(
            &Home::new(env.home().to_owned()),
            &ProductVersion::parse("0.1.0").unwrap(),
        );
        let settings_store = Settings::new(files, Product::Foxhound, owner);
        let (all_bodies, _) = settings_store
            .open(Opening {
                run: Some(Product::Foxhound),
                settings: serde_json::from_value(json!({
                    "crawl": {
                        "analysis": {
                            "budget_scope": "all_bodies",
                            "max_pending_bytes": 4_096,
                        }
                    },
                    "network": { "max_body_size": 1_024 },
                }))
                .unwrap(),
                ..Opening::default()
            })
            .await
            .unwrap();
        let (waiting, _) = settings_store
            .open(Opening {
                run: Some(Product::Foxhound),
                settings: serde_json::from_value(json!({
                    "crawl": {
                        "analysis": {
                            "budget_scope": "waiting",
                            "max_pending_bytes": 4_096,
                        }
                    },
                    "network": { "max_body_size": 1_024 },
                }))
                .unwrap(),
                ..Opening::default()
            })
            .await
            .unwrap();

        let rendered_html = format!("<html><body>{}</body></html>", "x".repeat(2_048));
        assert!(rendered_html.len() > 1_024);

        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let mut browser = FakeBrowser {
            rendered_html: Some((
                "https://shop.test/rendered".to_owned(),
                rendered_html.clone(),
            )),
            ..FakeBrowser::default()
        };

        let Err(refused) = drive(
            &mut played,
            &mut connection,
            super::document(&cdp, Some(&all_bodies)),
            &mut browser,
        )
        .await
        else {
            panic!("all_bodies must refuse rendered DOM exceeding network.max_body_size")
        };
        assert_eq!(refused.code(), RESPONSE_LIMIT_EXCEEDED.name);
        assert!(
            refused.message().contains(NETWORK_MAX_BODY_SIZE.name),
            "refusal must name network.max_body_size: {refused}"
        );

        let allowed = drive(
            &mut played,
            &mut connection,
            super::document(&cdp, Some(&waiting)),
            &mut browser,
        )
        .await
        .expect("waiting scope must allow the same rendered DOM");
        assert_eq!(allowed.html.as_str(), rendered_html);

        drop((cdp, driver, played, settings_store));
        connection.await;
    });
}

async fn granted_turn(cdp: &CdpPage, worlds: crate::page_worlds::PageWorlds) -> super::Turn {
    use crate::gesture_order::GestureOrder;
    let (mut order, _asks) = GestureOrder::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    order.ask(tx);
    let granted = rx.await.expect("gesture turn granted");
    super::Turn::granted(cdp.clone(), worlds, "locator.click", granted)
}

/// Focusing a child frame on a [`Turn`] routes follow-up calls (`call_guard`,
/// `call_guard_no_args`, `call_typed`) to that child frame, and the next
/// [`Turn::check`] automatically resets focus back to the main frame.
#[test]
fn turn_focus_child_frame_routes_follow_ups_and_check_resets_to_main_frame() {
    #[derive(Debug, Eq, PartialEq, serde::Deserialize)]
    struct ContextReply {
        value: i64,
    }

    const BUNDLE: &str = "(() => ({}))()";
    const FN_ARG: &str = "function(a){return a}";
    const FN_UNIT: &str = "function(){return 1}";

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let mut browser = FakeBrowser::default();
        let mut turn = granted_turn(&cdp, driver.worlds().clone()).await;

        let (child_ctx, _) = driver
            .worlds()
            .get_or_create_guard("oopif-child", "child-frame", || async { Ok::<_, ()>(42) })
            .await
            .expect("register child guard world");
        turn.focus_child_frame(
            TargetSession("oopif-child".to_owned()),
            "child-frame".to_owned(),
            child_ctx,
        );

        let child_guard: Option<ContextReply> = drive(
            &mut played,
            &mut connection,
            turn.call_guard(BUNDLE, FN_ARG, &(), false),
            &mut browser,
        )
        .await
        .ok()
        .expect("call_guard in child");
        let child_no_args: Option<ContextReply> = drive(
            &mut played,
            &mut connection,
            turn.call_guard_no_args(BUNDLE, FN_UNIT, false),
            &mut browser,
        )
        .await
        .ok()
        .expect("call_guard_no_args in child");
        let child_typed: Option<i64> = drive(
            &mut played,
            &mut connection,
            turn.call_typed(FN_UNIT, &()),
            &mut browser,
        )
        .await
        .ok()
        .expect("call_typed in child");
        assert_eq!(
            (child_guard, child_no_args, child_typed),
            (
                Some(ContextReply { value: 42 }),
                Some(ContextReply { value: 42 }),
                Some(42),
            )
        );

        // `Turn::check` clears child-frame focus and runs in the main frame,
        // and follow-up calls after `check` also target the main frame.
        let main_check: Option<ContextReply> = drive(
            &mut played,
            &mut connection,
            turn.check(BUNDLE, FN_ARG, &()),
            &mut browser,
        )
        .await
        .ok()
        .expect("check in main");
        let after_check_typed: Option<i64> = drive(
            &mut played,
            &mut connection,
            turn.call_typed(FN_UNIT, &()),
            &mut browser,
        )
        .await
        .ok()
        .expect("call_typed in main");
        assert_eq!(
            (main_check, after_check_typed),
            (Some(ContextReply { value: 1 }), Some(1))
        );

        let expected = vec![
            ("oopif-child".to_owned(), 42),
            (replay::SESSION.to_owned(), 1),
        ];
        assert_eq!(browser.called, expected);
        assert_eq!(browser.guard_installs, expected);
        let handle_sessions: Vec<&str> = browser
            .handle_calls
            .iter()
            .map(|(s, _, _)| s.as_str())
            .collect();
        assert_eq!(
            handle_sessions,
            vec!["oopif-child", "oopif-child", replay::SESSION]
        );

        drop((turn, cdp, driver, played));
        connection.await;
    });
}

/// A detached OOPIF session (`-32001 Session with given id not found`) is
/// treated as frame-gone rather than raising `page_crashed` on a live main
/// page: `call_guard_in_frame` skips it with `Ok(None)`, `Turn::check_in_frame`
/// yields `Unanswered::WorldGone`, and `evaluate_in_frame` returns an internal
/// error rather than `page_crashed`.
#[test]
fn oopif_target_gone_does_not_raise_page_crashed() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let mut browser = FakeBrowser::default();
        browser.gone_sessions.insert("oopif-dead".to_owned());

        let dead_session = TargetSession("oopif-dead".to_owned());
        let skipped = drive(
            &mut played,
            &mut connection,
            reads.call_guard_in_frame::<_, Value>(
                (&dead_session, "dead-frame"),
                "(() => ({}))()",
                "function(){return 1}",
                &(),
                "locator.count",
            ),
            &mut browser,
        )
        .await
        .expect("detached OOPIF should skip gracefully, not fail with page_crashed");
        assert!(skipped.is_none());

        let mut turn = granted_turn(&cdp, driver.worlds().clone()).await;
        let check = drive(
            &mut played,
            &mut connection,
            turn.check_in_frame::<_, Value>(
                (&dead_session, "dead-frame"),
                "(() => ({}))()",
                "function(){return 1}",
                &(),
            ),
            &mut browser,
        )
        .await;
        assert!(
            matches!(check, Err(crate::errors::Unanswered::WorldGone)),
            "detached OOPIF check must return WorldGone, not page_crashed"
        );

        let prepared = page_functions::prepare("() => 1", None, World::Isolated);
        let Err(eval_err) = drive(
            &mut played,
            &mut connection,
            reads.evaluate_in_frame(
                (&dead_session, "dead-frame"),
                &prepared,
                "locator.evaluate_all",
            ),
            &mut browser,
        )
        .await
        else {
            panic!("detached OOPIF evaluate_in_frame should fail without page_crashed");
        };
        assert_ne!(
            eval_err.code(),
            "page_crashed",
            "must not raise page_crashed: {eval_err:?}"
        );

        drop((turn, reads, cdp, driver, played));
        connection.await;
    });
}

/// When `evaluate_in_frame_main_world` hits `ContextGone` on a cached
/// subframe guard world, it forgets the stale context so the retry recreates
/// the world; and when `document` resolves to no object handle twice,
/// `evaluate_in_frame` returns an error rather than silent `{}` (`undefined`).
#[test]
fn subframe_main_world_forgets_stale_context_and_rejects_double_missing_document() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let reads = Reads::of(cdp.clone());
        let main_session = TargetSession(replay::SESSION.to_owned());
        let prepared = page_functions::prepare("() => 1", None, World::Main);

        // 1. Stale cached guard world context 1 -> forgotten on ContextGone -> retry uses context 2.
        let mut browser = FakeBrowser::default();
        let (stale_ctx, _) = driver
            .worlds()
            .get_or_create_guard(replay::SESSION, "sub-1", || async { Ok::<_, ()>(1) })
            .await
            .expect("seed stale context");
        assert_eq!(stale_ctx, 1);
        browser.next_context = 1;
        browser.dropped_contexts.insert(1);

        let retried = drive(
            &mut played,
            &mut connection,
            reads.evaluate_in_frame((&main_session, "sub-1"), &prepared, "locator.evaluate_all"),
            &mut browser,
        )
        .await
        .expect("retry after forgetting stale guard world should succeed");
        assert!(matches!(retried, Returned::Walked(_)));
        assert_eq!(
            browser.created,
            vec![(replay::SESSION.to_owned(), "sub-1".to_owned())],
            "stale context 1 must be forgotten so retry creates context 2"
        );

        // 2. Missing document handle twice returns an error instead of silent `{}`.
        browser.empty_doc_eval = true;
        let Err(err) = drive(
            &mut played,
            &mut connection,
            reads.evaluate_in_frame((&main_session, "sub-1"), &prepared, "locator.evaluate_all"),
            &mut browser,
        )
        .await
        else {
            panic!("missing document handle twice must not return silent undefined");
        };
        assert_ne!(
            err.code(),
            "page_crashed",
            "missing document handle twice must raise internal error, not page_crashed: {err:?}"
        );
        assert!(
            format!("{err:?}").contains("went away"),
            "unexpected error: {err:?}"
        );

        drop((reads, cdp, driver, played));
        connection.await;
    });
}
