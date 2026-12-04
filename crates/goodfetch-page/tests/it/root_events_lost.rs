//! A launched browser whose reader of its own events fell 4,096 behind runs
//! on (#3261): no Session is crashed and no crash is charged. What ends
//! instead is the browser's service: it opens no page any more, so the next
//! page the Run opens launches another browser, and it closes once its last
//! page closed. The whole engine runs over [`CertifiedFakeCdp`] on loopback
//! WebSocket; the first floods its own root events when a page's call asks it
//! to.

use std::time::Duration;

use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::{
    CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::session_counts::session::{Client, RUN, dependencies, engine};

/// How many events the browser sends at once with no session, its own: far
/// past the 4,096 a reader may hold, so the reader of the browser's own
/// events, which takes a share of them each turn while the connection reads
/// many more, falls behind.
const FLOOD: usize = 40_000;

/// Longer than a lost browser's end takes to be known, so a loss the flood
/// made would have reached the Session.
const SETTLED: Duration = Duration::from_millis(500);

/// What the browsers saw of the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// Whether the first browser flooded its own events.
    flooded: bool,
    /// Whether the engine launched a second browser.
    launched_second: bool,
    /// Whether the engine asked the first browser to close.
    closed_first: bool,
}

/// The root-event flood ([`FLOOD`] session-less events) followed by `reply`.
fn flood_with_reply(reply: Value) -> Vec<Value> {
    let event = json!({
        "method": "Animation.animationCanceled",
        "params": { "id": "animation" },
    });
    let mut messages = vec![event; FLOOD];
    messages.push(reply);
    messages
}

/// What the program met after the browser flooded its own events.
struct AfterTheFlood {
    /// The answer to a later call on the page open meanwhile.
    later: Value,
    /// The `page_crashes` amounts the Run counted in Usage.
    crashes: Vec<Value>,
    /// The answer to a page another Session opens next.
    next_page: Value,
    /// What the browsers saw once the first page closed.
    seen: Seen,
}

/// Starts a pooled [`CertifiedFakeCdp`] server whose first browser floods its
/// own root events on the first `Input.dispatchMouseEvent` and reports browser
/// launches/closes on `telling`.
fn start_flooding_pool(telling: watch::Sender<Seen>) -> CertifiedFakeCdpWs {
    CertifiedFakeCdpWs::start_factory(move |index| {
        if index == 0 {
            let telling = telling.clone();
            let hook = Box::new(
                move |cmd: &RecordedCdpCommand, _cdp: &mut CertifiedFakeCdp| {
                    if cmd.method == "Browser.close" {
                        telling.send_modify(|seen| seen.closed_first = true);
                        return CdpPipeAction::Forward;
                    }
                    if cmd.method == "Input.dispatchMouseEvent" {
                        let mut reply = json!({
                            "id": cmd.id,
                            "result": {},
                        });
                        if let Some(sid) = &cmd.session_id {
                            reply["sessionId"] = json!(sid);
                        }
                        if !telling.borrow().flooded {
                            telling.send_modify(|seen| seen.flooded = true);
                            return CdpPipeAction::Respond {
                                messages: flood_with_reply(reply),
                                close_transport: false,
                            };
                        }
                        return CdpPipeAction::Respond {
                            messages: vec![reply],
                            close_transport: false,
                        };
                    }
                    CdpPipeAction::Forward
                },
            );
            (CertifiedFakeCdp::new(), Some(hook))
        } else {
            telling.send_modify(|seen| seen.launched_second = true);
            (CertifiedFakeCdp::new(), None)
        }
    })
    .expect("CertifiedFakeCdp WebSocket pool starts")
}

/// Opens a page, has the browser flood its own events, waits for the
/// engine to settle, then calls on the page, reads the Run's Usage, opens a
/// page in another Session and closes the first.
fn after_the_flood() -> AfterTheFlood {
    let home = tempfile::tempdir().expect("the OS gives a temporary folder");
    let (telling, mut seen_rx) = watch::channel(Seen::default());
    let fake = start_flooding_pool(telling);
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let engine = engine(Metrics::none(), launcher);
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    let after = rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let program = async {
            let mut client = Client::connected(&dialer).await;
            let settings = Map::from_iter([("browser".to_owned(), json!({ "headless": false }))]);
            client.start_run(settings).await;
            let first = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": first["session_id"] }),
                )
                .await;
            let page_id = &opened["page_id"];
            client
                .call(
                    "page.mouse.move",
                    &json!({ "page_id": page_id, "x": 10.0, "y": 10.0 }),
                )
                .await;
            tokio::time::sleep(SETTLED).await;
            let later_call = client
                .start(
                    "page.mouse.move",
                    &json!({ "page_id": page_id, "x": 20.0, "y": 20.0 }),
                )
                .await;
            let later = client.answer(later_call).await;
            let usage = client.call("run.usage", &json!({ "run_id": RUN })).await;
            let crashes = usage["other"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|kind| kind["usage_kind"] == json!("page_crashes"))
                .map(|kind| kind["amount"].clone())
                .collect();
            let second = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opening = client
                .start(
                    "session.new_page",
                    &json!({ "session_id": second["session_id"] }),
                )
                .await;
            let next_page = client.answer(opening).await;
            client
                .call("page.close", &json!({ "page_id": page_id }))
                .await;
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                seen_rx.wait_for(|seen| seen.closed_first),
            )
            .await;
            let seen = *seen_rx.borrow();
            client.close().await;
            AfterTheFlood {
                later,
                crashes,
                next_page,
                seen,
            }
        };
        let dependencies = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, after) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            program,
        );
        ended.expect("the engine got its Connection");
        after
    });
    fake.shutdown();
    after
}

/// A launched browser whose reader of its own events fell behind crashes no
/// Session and charges no crash: the page open in it answers later calls.
/// It opens no page any more, so another Session's page launches a second
/// browser, and it closes once its last page closed.
#[test]
fn a_browser_whose_own_events_fell_behind_crashes_no_session_and_is_retired() {
    let AfterTheFlood {
        later,
        crashes,
        next_page,
        seen,
    } = after_the_flood();

    assert!(seen.flooded, "{seen:?}");
    assert!(later.get("result").is_some(), "{later}");
    assert_eq!(crashes, Vec::<Value>::new());
    assert!(next_page["result"]["page_id"].is_string(), "{next_page}");
    assert_eq!(
        (seen.launched_second, seen.closed_first),
        (true, true),
        "{seen:?}"
    );
}
