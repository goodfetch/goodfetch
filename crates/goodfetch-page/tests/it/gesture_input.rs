//! A Gesture's input goes out as one burst (ADRs 0019 and 0146): no event of
//! it waits for the browser's answer to the one before, and a Gesture cut at
//! its deadline, or cancelled, leaves no key and no button down. Two Gestures
//! sent at once on one page take turns, while reads go out beside them
//! (ADR 0085). The whole engine runs against pinned real Chrome for Testing
//! through a loopback WebSocket relay that forwards all JS/DOM/guard commands
//! untouched to real Chrome and withholds only the single chosen `Input.*`
//! command (spec `#4190`, zero ad-hoc JS mocking).
#![expect(
    clippy::disallowed_types,
    reason = "integration test binds a loopback WebSocket relay in front of real Chrome for Testing (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration test creates a temporary browser profile directory for real Chrome for Testing"
)]

use std::sync::LazyLock;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::{TestEnv, browser_cache, chrome_for_testing_debugged};
use rstest::rstest;
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::session_counts::session::{Client, RUN, dependencies, engine};

/// How long the relay may take to observe what the engine sends to real Chrome.
const HEARD: Duration = Duration::from_secs(30);

/// The action's window, in milliseconds.
const WINDOW: u64 = 500;

/// What the relay records when it releases the withheld input event to Chrome.
static RELEASED: LazyLock<Value> = LazyLock::new(|| json!({ "released": true }));

/// The input event `command` sends, by its type and its key, if any, or the
/// text it inserts; none for any other command.
fn input(command: &Value) -> Option<String> {
    let params = &command["params"];
    let kind = || params["type"].as_str();
    match command["method"].as_str()? {
        "Input.dispatchMouseEvent" => kind().map(str::to_owned),
        "Input.dispatchKeyEvent" => Some(format!("{} {}", kind()?, params["key"].as_str()?)),
        "Input.insertText" => Some(format!("insertText {}", params["text"].as_str()?)),
        _ => None,
    }
}

/// The input events among `commands`, in the order the browser read them.
fn inputs(commands: &[Value]) -> Vec<String> {
    commands.iter().filter_map(input).collect()
}

/// Loopback WebSocket relay in front of real Chrome for Testing: forwards
/// every CDP frame verbatim between Collie and Chrome, recording every
/// client-to-browser command in `heard`, and withholding only the first input
/// command matching `withheld` until `released` fires (or forever when `None`).
async fn proxy_chrome(
    listener: TcpListener,
    chrome_url: String,
    withheld: &str,
    heard: &watch::Sender<Vec<Value>>,
    mut released: Option<oneshot::Receiver<()>>,
) {
    let Ok((stream, _)) = listener.accept().await else {
        return;
    };
    let Ok(engine_ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let Ok(parsed) = Url::parse(&chrome_url) else {
        return;
    };
    let Some(host) = parsed.host_str() else {
        return;
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    let Ok(chrome_stream) = TcpStream::connect((host, port)).await else {
        return;
    };
    let Ok((chrome_ws, _)) = tokio_tungstenite::client_async(&chrome_url, chrome_stream).await
    else {
        return;
    };
    let (mut to_engine, mut from_engine) = engine_ws.split();
    let (mut to_chrome, mut from_chrome) = chrome_ws.split();
    let mut held: Option<Message> = None;

    loop {
        tokio::select! {
            incoming = from_engine.next() => {
                let Some(Ok(message)) = incoming else {
                    break;
                };
                if let Message::Text(ref text) = message
                    && let Ok(command) = serde_json::from_str::<Value>(text.as_str())
                {
                    let is_close = command["method"] == "Browser.close";
                    heard.send_modify(|commands| commands.push(command.clone()));
                    if held.is_none()
                        && input(&command).is_some_and(|event| event == withheld)
                    {
                        held = Some(message);
                        continue;
                    }
                    if to_chrome.send(message).await.is_err() || is_close {
                        break;
                    }
                    continue;
                }
                if to_chrome.send(message).await.is_err() {
                    break;
                }
            }
            outgoing = from_chrome.next() => {
                let Some(Ok(message)) = outgoing else {
                    break;
                };
                if to_engine.send(message).await.is_err() {
                    break;
                }
            }
            release = async { released.as_mut().expect("polled only while given").await },
                if held.is_some() && released.is_some() =>
            {
                released = None;
                heard.send_modify(|commands| commands.push(RELEASED.clone()));
                if release.is_ok()
                    && let Some(message) = held.take()
                    && to_chrome.send(message).await.is_err()
                {
                    break;
                }
            }
        }
    }
}

/// How a Gesture ends before its input is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// Its window passes.
    Deadline,
    /// Its call is cancelled once the browser heard the withheld event.
    Cancelled,
}

fn live_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts")
}

fn start_debugged_chrome(env: &TestEnv) -> goodfetch_test_support::DebuggedBrowser {
    let cache = browser_cache(env).expect("Chrome for Testing is installed");
    let profile = env.home().join("debugged-profile");
    std::fs::create_dir_all(&profile).expect("debugged profile directory");
    chrome_for_testing_debugged(env, &cache, &profile, &[] as &[&str])
        .expect("debugged Chrome for Testing starts")
}

/// Calls `operation` with `params` on a real Chrome page whose CDP relay
/// withholds the input event `withheld`, until `cut`: the error it raises
/// and the input events the relay observed.
fn cut_gesture(
    cut: Cut,
    operation: &str,
    mut params: Value,
    withheld: &str,
) -> (Value, Vec<String>) {
    let env = TestEnv::new();
    let debugged = start_debugged_chrome(&env);
    let chrome_url = debugged.url.clone();

    let (telling, mut heard) = watch::channel(Vec::new());
    let settings = Map::from_iter([
        ("browser".to_owned(), json!({ "headless": false })),
        ("timeout".to_owned(), json!({ "action": WINDOW })),
    ]);
    let error = live_runtime().block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("invariant: loopback binds");
        let proxy_url = format!(
            "ws://{}/devtools/browser/gesture-proxy",
            listener.local_addr().expect("invariant: bound")
        );
        let engine = engine(Metrics::none(), Launcher::cdp_endpoint(&proxy_url, None));
        let (network, dialer) = transport::in_memory();
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { document.body.innerHTML = '<input id=\"target\" type=\"text\" value=\"existing\">'; }",
                    }),
                )
                .await;
            params["locator"] = json!({ "page_id": page_id, "selector": "#target" });
            let id = client.start(operation, &params).await;
            if cut == Cut::Cancelled {
                let sent = heard
                    .wait_for(|commands| inputs(commands).iter().any(|event| event == withheld));
                let _ = tokio::time::timeout(HEARD, sent)
                    .await
                    .expect("the withheld event is sent");
                client
                    .write(
                        &json!({ "jsonrpc": "2.0", "method": "$/cancel", "params": { "id": id } }),
                    )
                    .await;
            }
            let answer = client.answer(id).await;
            client.close().await;
            answer["error"].clone()
        };
        let dependencies = Dependencies {
            clock: Clock::system(),
            ..dependencies(env.home())
        };
        let (ended, error, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client,
            proxy_chrome(listener, chrome_url, withheld, &telling, None),
        );
        ended.expect("the engine got its Connection");
        error
    });
    let _ = debugged.process.stop();
    (error, inputs(&heard.borrow()))
}

/// The events of a click.
const CLICK: [&str; 3] = ["mouseMoved", "mousePressed", "mouseReleased"];

/// The events of a press of `Control+a`.
const COMBINATION: [&str; 4] = [
    "rawKeyDown Control",
    "rawKeyDown a",
    "keyUp a",
    "keyUp Control",
];

/// The events of a fill with no text, which deletes the field's.
const DELETION: [&str; 2] = ["rawKeyDown Delete", "keyUp Delete"];

/// A Gesture whose window passes with one of its input events unanswered
/// ends at its deadline, and the browser received every one of them, those
/// that release its keys and buttons among them.
#[rstest]
/// Covers: `operation:locator.click`
#[case::a_click_at_its_first_event("locator.click", json!({}), "mouseMoved", &CLICK)]
/// Covers: `operation:locator.click`
#[case::a_click_at_its_press("locator.click", json!({}), "mousePressed", &CLICK)]
/// Covers: `operation:locator.press`
#[case::a_combination_at_its_first_key_up(
    "locator.press",
    json!({ "key": "Control+a" }),
    "keyUp a",
    &COMBINATION,
)]
#[case::a_combination_at_its_modifier(
    "locator.press",
    json!({ "key": "Control+a" }),
    "rawKeyDown Control",
    &COMBINATION,
)]
/// Covers: `operation:locator.fill`
#[case::an_emptied_field_at_its_key_down(
    "locator.fill",
    json!({ "value": "" }),
    "rawKeyDown Delete",
    &DELETION,
)]
fn a_gesture_past_its_deadline_sent_all_its_input(
    #[case] operation: &str,
    #[case] params: Value,
    #[case] withheld: &str,
    #[case] events: &[&str],
) {
    let (error, heard) = cut_gesture(Cut::Deadline, operation, params, withheld);

    assert_eq!(error["data"]["code"], "deadline_exceeded", "{error}");
    assert_eq!(heard, events);
}

/// A Gesture cancelled with one of its input events unanswered leaves no key
/// and no button down either.
#[rstest]
/// Covers: `operation:locator.click`
#[case::a_click_at_its_press("locator.click", json!({}), "mousePressed", &CLICK)]
/// Covers: `operation:locator.press`
#[case::a_combination_at_its_key(
    "locator.press",
    json!({ "key": "Control+a" }),
    "rawKeyDown a",
    &COMBINATION,
)]
fn a_cancelled_gesture_sent_all_its_input(
    #[case] operation: &str,
    #[case] params: Value,
    #[case] withheld: &str,
    #[case] events: &[&str],
) {
    let (error, heard) = cut_gesture(Cut::Cancelled, operation, params, withheld);

    assert_eq!(error["data"]["code"], "call_cancelled", "{error}");
    assert_eq!(heard, events);
}

/// How many reads the program sends while a fill waits on the browser.
const READS: usize = 10;

/// The function `page.read` calls in the page.
const READ_FIELDS: &str = include_str!("../../src/fields/read.js");

fn two_fills_fixture_html() -> String {
    use std::fmt::Write as _;
    let mut html =
        String::from("<input id=\"first\" type=\"text\"><input id=\"second\" type=\"text\">");
    for index in 0..READS {
        let _ = write!(html, "<div id=\"item-{index}\">item-{index}</div>");
    }
    html
}

async fn bind_proxy_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("invariant: loopback binds");
    let proxy_url = format!(
        "ws://{}/devtools/browser/gesture-proxy",
        listener.local_addr().expect("invariant: bound")
    );
    (listener, proxy_url)
}

/// Two fills sent at once on one page take turns: the second's check and
/// text go out only once the browser answered the first's text. Ten reads of
/// an element's text, sent while the first waits, go out beside it, one
/// command each, and answer.
/// Covers: `story:5-7`, `operation:locator.fill`, `operation:page.read`
#[test]
fn two_fills_at_once_take_turns_while_reads_answer_beside_them() {
    let env = TestEnv::new();
    let debugged = start_debugged_chrome(&env);
    let chrome_url = debugged.url.clone();

    let (telling, mut heard) = watch::channel(Vec::new());
    let (release, released) = oneshot::channel();
    let settings = Map::from_iter([
        ("browser".to_owned(), json!({ "headless": false })),
        ("timeout".to_owned(), json!({ "action": 30_000 })),
    ]);
    let withheld = "insertText one";
    let (reads, fills, before) = live_runtime().block_on(async {
        let (listener, proxy_url) = bind_proxy_listener().await;
        let engine = engine(Metrics::none(), Launcher::cdp_endpoint(&proxy_url, None));
        let (network, dialer) = transport::in_memory();
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page = &opened["page_id"];
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page,
                        "function": "(html) => { document.body.innerHTML = html; }",
                        "arg": two_fills_fixture_html(),
                    }),
                )
                .await;
            let fill = |selector: &str, value: &str| {
                json!({ "locator": { "page_id": page, "selector": selector }, "value": value })
            };
            let first = client.start("locator.fill", &fill("#first", "one")).await;
            let sent = heard
                .wait_for(|commands| inputs(commands).iter().any(|event| event == withheld));
            assert!(
                tokio::time::timeout(HEARD, sent).await.is_ok(),
                "the first fill's text is sent: {:#?}",
                heard.borrow()
            );
            let before = heard.borrow().len();
            let second = client.start("locator.fill", &fill("#second", "two")).await;
            let mut started = Vec::new();
            for index in 0..READS {
                let field = json!({ "locator": { "kind": "css", "selector": format!("#item-{index}") } });
                started.push(
                    client
                        .start("page.read", &json!({ "page_id": page, "fields": { "text": field } }))
                        .await,
                );
            }
            let mut reads = Vec::new();
            for id in started {
                reads.push(client.answer(id).await);
            }
            release.send(()).expect("the browser waits for it");
            let fills = [client.answer(first).await, client.answer(second).await];
            client.close().await;
            (reads, fills, before)
        };
        let (ended, outcome, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies(env.home())),
            client,
            proxy_chrome(listener, chrome_url, withheld, &telling, Some(released)),
        );
        ended.expect("the engine got its Connection");
        outcome
    });
    let _ = debugged.process.stop();
    let heard = heard.borrow().clone();
    let at = heard
        .iter()
        .position(|command| *command == *RELEASED)
        .expect("the browser answered the first fill's text");
    let meanwhile = &heard[before..at];

    let unanswered: Vec<&Value> = reads
        .iter()
        .chain(&fills)
        .filter(|answer| answer.get("result").is_none())
        .collect();
    assert!(unanswered.is_empty(), "{unanswered:?}");
    let (read, worlds): (Vec<&Value>, Vec<&Value>) = meanwhile
        .iter()
        .partition(|command| command["params"]["functionDeclaration"] == READ_FIELDS);
    assert_eq!(read.len(), READS, "{meanwhile:#?}");
    // Reads reuse the document's kept guard world (#3237): no extra
    // `Page.createIsolatedWorld` is sent while the reads run.
    assert!(worlds.is_empty(), "{meanwhile:#?}");
    assert_eq!(inputs(&heard), ["insertText one", "insertText two"]);
}
