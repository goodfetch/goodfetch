//! A remote Daemon's dropped link (spec 606, ADR 0079), played by the
//! Scripted engine from the TypeScript Client's scripts: the engine drops
//! the Client with no close, then plays the rest of its script to the next
//! Client that connects. The Client reaches it again by itself, greets it
//! with the same `hello`, resubscribes after the last event it read and
//! resumes a stream of Records after the last one it read, each with the
//! credits it still had, and sends again what it was waiting for only when
//! the catalog classes it a read or an idempotent write; an Effect in
//! flight fails with `connection_lost`. Each case plays over a WebSocket to
//! the Scripted engine as an Exposed Daemon, which exits 0 only once every
//! step played, so its exit says the Client sent exactly what the script
//! holds after the drop; and over the in-memory network, whose player
//! fails on a message the script does not hold. The cases no script holds,
//! reaching the engine again past `timeout.connect`, a call's own timeout
//! while it waits for the new link, and a page's listener lost, play over
//! the in-memory network on the paused clock, the test the engine.

use std::cell::RefCell;
use std::future::Future;
use std::io::{self, BufReader};
use std::pin::Pin;
use std::time::Duration;

use goodfetch_collie_client::transport::{Dial, Endpoint, ExposedDaemon, Link, Network};
use goodfetch_collie_client::{
    ClientConnection, ConnectTimeout, ConnectionRuntime, Error, ErrorCode, ListenerQueue, events,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    ConnectionOverloadedDetails, DeadlineExceededDetails, HelloParams, OverloadedBound, WaitedFor,
};
use goodfetch_test_support::{Ending, Script, TestEnv, case_logs, engine_script, play_relinking};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, Lines, ReadHalf,
    WriteHalf,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::connection::{hello, reply, said};
use crate::scripted_daemon::daemon_hello;

/// The script of a Session's listener whose Subscription resumes.
const RESUBSCRIBES: &str = "connect/remote-drop-resubscribes.json";

/// The script of a read sent again beside an Effect that fails.
const RESENDS_A_READ: &str = "connect/remote-drop-resends-a-read.json";

/// The script of a stream of Records that resumes.
const RESUMES_RECORDS: &str = "connect/remote-drop-resumes-records.json";

/// The credits a stream of a Product's items grants once sent: 16 here,
/// where the TypeScript Client grants 64.
const RECORD_CREDITS: u64 = 16;

/// How a case reaches the Scripted engine.
#[derive(Clone, Copy, Debug)]
enum Reached {
    /// Over a WebSocket, the Scripted engine an Exposed Daemon.
    WebSocket,
    /// Over the in-memory network, the script played in the test.
    InMemory,
}

/// `script` of the corpus as this Client plays it: each `hello` this
/// Client's `hello`, each id the script's messages name one more, as this
/// Client numbers its calls from 1 and the TypeScript Client from 0, and
/// each `$/credit` of a stream of Records less the credits the TypeScript
/// Client grants past this one's.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the corpus's script before any async worker runs"
)]
fn played(script: &str, hello: &HelloParams) -> Value {
    let mut played: Value =
        serde_json::from_slice(&std::fs::read(engine_script(script)).unwrap()).unwrap();
    let records = script == RESUMES_RECORDS;
    for step in played["steps"].as_array_mut().unwrap() {
        if step.pointer("/expect/method") == Some(&json!("hello")) {
            step["expect"]["params"] = serde_json::to_value(hello).unwrap();
        }
        for named in ["/expect/params/id", "/send/notification/params/id"] {
            if let Some(Value::Number(id)) = step.pointer_mut(named) {
                *id = (id.as_u64().unwrap() + 1).into();
            }
        }
        if records && step.pointer("/expect/method") == Some(&json!("$/credit")) {
            let credits = &mut step["expect"]["params"]["credits"];
            *credits = (credits.as_u64().unwrap() - (64 - RECORD_CREDITS)).into();
        }
    }
    played
}

/// Plays `script` with `hello` to `program`, reaching the engine as
/// `reached` says, and checks the engine played every step.
fn playing<T>(
    reached: Reached,
    script: &str,
    hello: HelloParams,
    program: impl AsyncFnOnce(Network, Endpoint, HelloParams) -> T,
) -> T {
    let env = TestEnv::new();
    let played = played(script, &hello);
    let runtime = goodfetch_test_support::real_time_runtime();
    match reached {
        Reached::WebSocket => {
            let (process, endpoint) = remote_daemon(&env, &played);
            let read = runtime.block_on(program(Network::Os, endpoint, hello));
            let status = process.child().wait().unwrap();
            assert!(status.success(), "the Scripted Daemon ended with {status}");
            read
        }
        Reached::InMemory => play_value_in_memory(&played, hello, program),
    }
}

/// Plays an already-adjusted corpus `script` over the relinking in-memory
/// network (`Endpoint::Exposed`), invoking `on_entry` for every wire line
/// recorded by the scripted engine and asserting the script finishes cleanly.
#[cfg(unix)]
pub(crate) fn play_corpus_in_memory<T>(
    script: &str,
    hello: HelloParams,
    on_entry: impl FnMut(&Value) + Send + 'static,
    program: impl AsyncFnOnce(Network, Endpoint, HelloParams) -> T,
) -> T {
    let adjusted = played(script, &hello);
    play_value_in_memory_observing(&adjusted, hello, on_entry, program)
}

fn play_value_in_memory<T>(
    played: &Value,
    hello: HelloParams,
    program: impl AsyncFnOnce(Network, Endpoint, HelloParams) -> T,
) -> T {
    play_value_in_memory_observing(played, hello, |_| {}, program)
}

struct RecordObserver<F> {
    buf: Vec<u8>,
    on_entry: F,
}

impl<F: FnMut(&Value)> io::Write for RecordObserver<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            if let Ok(entry) = serde_json::from_slice::<Value>(&line) {
                (self.on_entry)(&entry);
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn play_value_in_memory_observing<T>(
    played: &Value,
    hello: HelloParams,
    on_entry: impl FnMut(&Value) + Send + 'static,
    program: impl AsyncFnOnce(Network, Endpoint, HelloParams) -> T,
) -> T {
    let runtime = goodfetch_test_support::real_time_runtime();
    let script: Script = serde_json::from_value(played.clone()).unwrap();
    let (links, dialed) = mpsc::channel(16);
    let handle = runtime.handle().clone();
    #[expect(
        clippy::disallowed_methods,
        reason = "the player blocks on its links, outside the runtime the Client runs on"
    )]
    let engine_thread = std::thread::spawn(move || {
        let engine = EngineEnd::new(handle, dialed);
        let observer = RecordObserver {
            buf: Vec::new(),
            on_entry,
        };
        play_relinking(&script, BufReader::new(&engine), &engine, observer, || {
            engine.relink()
        })
    });
    let read = runtime.block_on(program(
        Network::in_memory(Relinked(links)),
        exposed(),
        hello,
    ));
    assert_eq!(engine_thread.join().unwrap().unwrap(), Ending::Finished);
    read
}

/// Starts the Scripted engine playing `script` as an Exposed Daemon, which
/// takes only its own `Origin` and answers this Client's subprotocol, and
/// returns it with its endpoint.
fn remote_daemon(env: &TestEnv, script: &Value) -> (goodfetch_test_support::Process, Endpoint) {
    let (process, endpoint, _url) =
        crate::scripted_daemon::ws_scripted_daemon(env, "script.json", script);
    (process, endpoint)
}

/// A remote Daemon's endpoint, which the in-memory network reaches all the
/// same.
fn exposed() -> Endpoint {
    Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 7878,
        authority: "127.0.0.1:7878".to_owned(),
        tls: false,
        ca_file: None,
    })
}

/// An in-memory network whose every dial hands the engine's end of a new
/// link to the player.
struct Relinked(mpsc::Sender<DuplexStream>);

impl Dial for Relinked {
    fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
        let (client, engine) = tokio::io::duplex(64 * 1024);
        let links = self.0.clone();
        Box::pin(async move {
            links.send(engine).await.map_err(io::Error::other)?;
            let (reader, writer) = tokio::io::split(client);
            Ok(Link::new(reader, writer))
        })
    }
}

/// The player's end of the link the Client dialed last, read and written
/// from the player's thread through the Client's runtime.
struct EngineEnd {
    runtime: Handle,
    dialed: RefCell<mpsc::Receiver<DuplexStream>>,
    current: RefCell<Option<DuplexStream>>,
}

impl EngineEnd {
    /// The end of the first link the Client dials.
    fn new(runtime: Handle, dialed: mpsc::Receiver<DuplexStream>) -> Self {
        let engine = Self {
            runtime,
            dialed: RefCell::new(dialed),
            current: RefCell::new(None),
        };
        engine.relink().unwrap();
        engine
    }

    /// Drops the current link, with no close, and waits for the next one
    /// the Client dials.
    fn relink(&self) -> io::Result<()> {
        self.current.borrow_mut().take();
        let next = self
            .dialed
            .borrow_mut()
            .blocking_recv()
            .ok_or_else(|| io::Error::other("the Client dials no more"))?;
        *self.current.borrow_mut() = Some(next);
        Ok(())
    }
}

impl io::Read for &EngineEnd {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.current.borrow_mut().as_mut() {
            Some(link) => self.runtime.block_on(link.read(buf)),
            None => Ok(0),
        }
    }
}

impl io::Write for &EngineEnd {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.current.borrow_mut().as_mut() {
            Some(link) => self.runtime.block_on(link.write(buf)),
            None => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.current.borrow_mut().as_mut() {
            Some(link) => self.runtime.block_on(link.flush()),
            None => Ok(()),
        }
    }
}

/// Opens a Connection to `endpoint` over `network` with `hello`.
async fn connected(network: Network, endpoint: Endpoint, hello: HelloParams) -> ClientConnection {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(Handle::current()),
        &network,
        &endpoint,
        hello,
    )
    .await
    .unwrap();
    connection
}

/// Starts a Run, listens to a Session's pages, reads two, then stops
/// listening, finishes the Run and closes the Connection: the pages read.
async fn two_pages(network: Network, endpoint: Endpoint, hello: HelloParams) -> [String; 2] {
    let connection = connected(network, endpoint, hello).await;
    let run = connection.start().await.unwrap();
    let session = run.new_session().await.unwrap();
    let mut pages = session.events(events::Page);
    let first = pages.next().await.unwrap().unwrap();
    let second = pages.next().await.unwrap().unwrap();
    drop(pages);
    run.finish().await.unwrap();
    connection.close().await.unwrap();
    [first.id().0.clone(), second.id().0.clone()]
}

/// The engine drops the link after the Session's first page: the Client
/// greets it again and resubscribes after that page, with the credits it
/// still had, and sends `session.on` again by its id, so the listener
/// loses no page.
///
/// Covers: `story:11-6`, `story:3-9`
#[rstest::rstest]
fn a_dropped_link_resubscribes_after_the_last_event_read(
    #[values(Reached::WebSocket, Reached::InMemory)] reached: Reached,
) {
    let pages = playing(reached, RESUBSCRIBES, daemon_hello(), two_pages);

    assert_eq!(pages, ["page-1", "page-2"].map(str::to_owned));
}

/// What [`resent_and_lost`] reads: the Effect's failure and the read's
/// answer.
type ResentAndLost = (Error, Value);

/// Starts a Run, then opens a page, an Effect, and lists the Runs with
/// the raw call, a read, both in flight as the link drops; then finishes
/// the Run and closes the Connection.
async fn resent_and_lost(
    network: Network,
    endpoint: Endpoint,
    hello: HelloParams,
) -> ResentAndLost {
    let connection = connected(network, endpoint, hello).await;
    let run = connection.start().await.unwrap();
    let (page, listed) = tokio::join!(run.new_page(), connection.raw_call("run.list"));
    let lost = page.err().unwrap();
    let listed = listed.unwrap();
    run.finish().await.unwrap();
    connection.close().await.unwrap();
    (lost, listed)
}

/// What the read and the Effect in flight as the link dropped come to:
/// the read is sent again and answered; the Effect fails with
/// `connection_lost`, never sent again.
fn assert_resent_and_lost((lost, listed): &ResentAndLost) {
    assert_eq!(
        (lost.code(), lost.operation(), listed),
        (
            ErrorCode::CONNECTION_LOST,
            Some("run.new_page"),
            &json!({"runs": []})
        ),
        "{lost:?}"
    );
}

/// The `dropped-link-resends-reads` client conformance case, played by
/// the Scripted engine as an Exposed Daemon.
///
/// Covers: `story:11-6`, `story:11-32`, `error:connection_lost`
#[test]
fn a_dropped_link_resends_a_read_and_loses_an_effect() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "dropped-link-resends-reads",
        RustMode::Daemon,
    )
    .unwrap();

    let read = playing(
        Reached::WebSocket,
        RESENDS_A_READ,
        daemon_hello(),
        resent_and_lost,
    );

    assert_resent_and_lost(&read);
}

/// The same over the in-memory network.
///
/// Covers: `story:11-6`, `story:11-32`, `error:connection_lost`
#[test]
fn a_dropped_in_memory_link_resends_a_read_and_loses_an_effect() {
    let read = playing(
        Reached::InMemory,
        RESENDS_A_READ,
        daemon_hello(),
        resent_and_lost,
    );

    assert_resent_and_lost(&read);
}

/// Starts the crawl, reads its Records to the stream's end, then finishes
/// the Run and closes the Connection: each Record's number.
async fn records(network: Network, endpoint: Endpoint, hello: HelloParams) -> Vec<u64> {
    let connection = connected(network, endpoint, hello).await;
    let crawl = json!({
        "labels": {"listing": {}, "product": {}},
        "datasets": [{"name": "products", "key": ["id"]}],
        "seeds": [{"url": "https://shop.test/a", "label": "listing"}],
        "run_id": "nightly",
    });
    connection
        .call::<Value>("crawl.start", &crawl)
        .await
        .unwrap();
    let mut read = connection.stream::<Value>(
        "run.records",
        &json!({"run_id": "nightly", "dataset": "products"}),
        "$/record",
    );
    let mut numbers = Vec::new();
    while let Some(record) = read.next().await {
        numbers.push(record.unwrap()["record"]["number"].as_u64().unwrap());
    }
    connection
        .call::<Value>("run.finish", &json!({"run_id": "nightly"}))
        .await
        .unwrap();
    connection.close().await.unwrap();
    numbers
}

/// The engine drops the link after the first Record: the Client greets it
/// again and sends `run.records` again by its id, after that Record, with
/// the credits it still had, so the stream loses no Record.
///
/// Covers: `story:11-6`
#[rstest::rstest]
fn a_dropped_link_resumes_a_stream_of_records_after_the_last_read(
    #[values(Reached::WebSocket, Reached::InMemory)] reached: Reached,
) {
    let hello = HelloParams {
        needs: Some(Product::Foxhound),
        ..daemon_hello()
    };

    let numbers = playing(reached, RESUMES_RECORDS, hello, records);

    assert_eq!(numbers, [1, 2]);
}

/// The engine's ends of the links a Connection dials over the in-memory
/// network, which the test reads and writes on the Client's runtime.
struct Peer(mpsc::Receiver<DuplexStream>);

impl Peer {
    /// The network whose dials reach the peer.
    fn network() -> (Network, Self) {
        let (links, dialed) = mpsc::channel(16);
        (Network::in_memory(Relinked(links)), Self(dialed))
    }

    /// The engine's end of the next link the Client dials.
    async fn accept(&mut self) -> PeerLink {
        let (reader, writer) = tokio::io::split(self.0.recv().await.unwrap());
        PeerLink {
            lines: tokio::io::BufReader::new(reader).lines(),
            writer,
        }
    }
}

/// The engine's end of one link.
struct PeerLink {
    lines: Lines<tokio::io::BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
}

impl PeerLink {
    /// The next line the Client wrote.
    async fn line(&mut self) -> String {
        self.lines.next_line().await.unwrap().unwrap()
    }

    /// Reads `hello` and answers it.
    async fn greeted(&mut self) {
        let hello = self.line().await;
        assert!(hello.contains(r#""method":"hello""#), "{hello}");
        self.writer
            .write_all(&reply(&hello, &said()))
            .await
            .unwrap();
    }

    /// Every line the Client wrote until it closed the link.
    async fn rest(mut self) -> Vec<String> {
        let mut rest = Vec::new();
        while let Some(line) = self.lines.next_line().await.unwrap() {
            rest.push(line);
        }
        rest
    }
}

/// A Connection to a remote Daemon opened within `timeout` over the
/// in-memory network, the peer it reaches and the engine's end of its
/// first link, greeted.
async fn opened(timeout: ConnectTimeout) -> (ClientConnection, Peer, PeerLink) {
    let (network, mut peer) = Peer::network();
    let endpoint = exposed();
    let (opened, link) = tokio::join!(
        ClientConnection::open_within(
            ConnectionRuntime::driven(Handle::current()),
            &network,
            &endpoint,
            hello(),
            timeout,
            ListenerQueue::DEFAULT,
            None,
            None,
        ),
        async {
            let mut link = peer.accept().await;
            link.greeted().await;
            link
        },
    );
    (opened.unwrap().0, peer, link)
}

/// The engine drops the link and takes no other: past `timeout.connect`,
/// counted from the drop, the Client stops trying, and the read it held to
/// send again fails with `closed`, as does every later call.
///
/// Covers: `story:11-6`, `setting:timeout.connect`
#[test]
fn a_link_not_reached_again_within_timeout_connect_closes_the_connection() {
    let runtime = goodfetch_test_support::runtime();

    let (held, later) = runtime.block_on(async {
        let (connection, peer, mut link) =
            opened(ConnectTimeout::after(Duration::from_secs(2))).await;
        let (held, ()) = tokio::join!(connection.raw_call("run.list"), async move {
            link.line().await;
            drop((link, peer));
        });
        (held, connection.raw_call("run.list").await)
    });

    let codes = [held, later].map(|failed| failed.unwrap_err().code());
    assert_eq!(codes, [ErrorCode::CLOSED; 2]);
}

/// An uncapped replacement link can send both the retried read and the
/// read queued behind it before either gets an answer.
///
/// Covers: `story:11-6`
#[test]
fn a_new_link_without_a_cap_releases_the_old_links_queue() {
    goodfetch_test_support::runtime().block_on(async {
        let (network, mut peer) = Peer::network();
        let (connection, mut first) = tokio::join!(connected(network, exposed(), hello()), async {
            let mut link = peer.accept().await;
            let greeting = link.line().await;
            let mut capped = said();
            capped["max_calls_in_flight"] = json!(1);
            link.writer
                .write_all(&reply(&greeting, &capped))
                .await
                .unwrap();
            link
        });
        let relink = async {
            let original = first.line().await;
            first.writer.shutdown().await.unwrap();
            assert_eq!(first.rest().await, Vec::<String>::new());
            let mut next = peer.accept().await;
            next.greeted().await;
            let resent = next.line().await;
            assert_eq!(resent, original);
            let following = tokio::time::timeout(Duration::from_secs(1), next.line())
                .await
                .expect("the first link's cap still held the second read");
            let request: Value = serde_json::from_str(&following).unwrap();
            assert_eq!(request["params"]["text"], "second");
            for request in [resent, following] {
                next.writer
                    .write_all(&reply(&request, &json!({"runs": []})))
                    .await
                    .unwrap();
            }
            next
        };
        let list = |text| connection.call::<Value>("run.list", &json!({"text": text}));
        let (retried, queued, next) = tokio::join!(biased; list("first"), list("second"), relink);
        assert_eq!(retried.unwrap(), json!({"runs": []}));
        assert_eq!(queued.unwrap(), json!({"runs": []}));
        connection.close().await.unwrap();
        assert_eq!(next.rest().await, Vec::<String>::new());
    });
}

/// Submit inside the wake itself. Polling after the correlator yields
/// would miss a lost Effect released before the retry reserves its bytes.
struct Caller {
    connection: ClientConnection,
    result: std::sync::OnceLock<std::task::Poll<Result<Value, Error>>>,
}

impl std::task::Wake for Caller {
    fn wake(self: std::sync::Arc<Self>) {
        use std::future::IntoFuture as _;
        use std::task::{Context, Waker};

        let mut call = self
            .connection
            .call::<Value>("run.list", &json!({}))
            .into_future();
        self.result
            .set(call.as_mut().poll(&mut Context::from_waker(Waker::noop())))
            .unwrap();
    }
}

/// Covers: `story:11-6`, `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[rstest::rstest]
#[case::written(3, true)]
#[case::partial(100 * 1024, false)]
fn a_retried_read_counts_towards_the_byte_bound_when_a_lost_call_wakes(
    #[case] text_len: usize,
    #[case] complete: bool,
) {
    use std::future::IntoFuture as _;
    use std::sync::{Arc, OnceLock};
    use std::task::{Context, Poll, Waker};

    goodfetch_test_support::runtime().block_on(async {
        let (network, mut peer) = Peer::network();
        let mut greeting = hello();
        greeting.settings = serde_json::from_value(json!({
            "connection": {"max_pending_calls": 2, "max_queued_write_bytes": 1}
        }))
        .unwrap();
        let (connection, mut first) =
            tokio::join!(connected(network, exposed(), greeting), async {
                let mut link = peer.accept().await;
                link.greeted().await;
                link
            });
        let caller = Arc::new(Caller {
            connection: connection.clone(),
            result: OnceLock::new(),
        });
        let waker = Waker::from(Arc::clone(&caller));
        let mut effect = connection
            .call::<Value>(
                "run.new_page",
                &json!({"run_id":"01ke6p4ym0j8x3v5wq2rtbn7hc"}),
            )
            .into_future();
        assert!(
            effect
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert_eq!(
            serde_json::from_str::<Value>(&first.line().await).unwrap()["method"],
            "run.new_page"
        );
        let params = json!({"text": "x".repeat(text_len)});
        let mut read = connection.call::<Value>("run.list", &params).into_future();
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        // The large request cannot fit in the 64 KiB link.
        let original = first.lines.get_mut().fill_buf().await.unwrap();
        assert_ne!(original, b"");
        assert_eq!(original.ends_with(b"\n"), complete);

        first.writer.shutdown().await.unwrap();
        let mut second = peer.accept().await;
        let Poll::Ready(Err(error)) = caller.result.get().unwrap() else {
            panic!("the woken caller was not refused immediately");
        };
        assert_eq!(error.code(), ErrorCode::CONNECTION_OVERLOADED);
        assert_eq!(
            error.details::<ConnectionOverloadedDetails>(),
            Some(ConnectionOverloadedDetails {
                bound: OverloadedBound::QueuedWriteBytes,
                value: 1,
            })
        );
        second.greeted().await;
        let resent = second.line().await;
        assert!(format!("{resent}\n").as_bytes().starts_with(original));
        let request: Value = serde_json::from_str(&resent).unwrap();
        assert_eq!(request["method"], "run.list");
        assert_eq!(request["params"], params);
        second
            .writer
            .write_all(&reply(&resent, &json!({"runs": []})))
            .await
            .unwrap();
        assert_resent_and_lost(&(effect.await.unwrap_err(), read.await.unwrap()));
        connection.close().await.unwrap();
        assert_eq!(second.rest().await, Vec::<String>::new());
    });
}

/// While a read waits for a new link it still occupies a caller's
/// place and its line counts as waiting to be written. The new `hello`
/// and resend can go ahead. A later call can use the same bounds.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `error:connection_overloaded`
#[rstest::rstest]
#[case::calls("max_pending_calls", OverloadedBound::PendingCalls)]
#[case::bytes("max_queued_write_bytes", OverloadedBound::QueuedWriteBytes)]
fn a_read_keeps_its_reservation_across_a_reconnect(
    #[case] setting: &str,
    #[case] bound: OverloadedBound,
) {
    use std::future::IntoFuture as _;
    use std::task::Poll;

    goodfetch_test_support::runtime().block_on(async {
        let (network, mut peer) = Peer::network();
        let mut hello = hello();
        hello.settings = serde_json::from_value(json!({
            "connection": { (setting): 1 }
        }))
        .unwrap();
        let (connection, mut first) = tokio::join!(connected(network, exposed(), hello), async {
            let mut link = peer.accept().await;
            link.greeted().await;
            link
        });
        let (held, mut next) = tokio::join!(
            async { connection.raw_call("run.list").await.unwrap() },
            async {
                let original = first.line().await;
                drop(first);
                let mut next = peer.accept().await;
                let mut excess = connection
                    .call::<Value>("run.list", &json!({}))
                    .into_future();
                let refusal =
                    std::future::poll_fn(|context| Poll::Ready(excess.as_mut().poll(context)))
                        .await;
                let Poll::Ready(Err(error)) = refusal else {
                    panic!("expected an immediate refusal, got {refusal:?}");
                };
                assert_eq!(error.code(), ErrorCode::CONNECTION_OVERLOADED);
                assert_eq!(
                    error.details::<ConnectionOverloadedDetails>(),
                    Some(ConnectionOverloadedDetails { bound, value: 1 })
                );
                next.greeted().await;
                let resent = next.line().await;
                assert_eq!(resent, original);
                next.writer
                    .write_all(&reply(&resent, &json!({"runs": []})))
                    .await
                    .unwrap();
                next
            }
        );
        assert_eq!(held, json!({"runs": []}));
        let (later, ()) = tokio::join!(
            async { connection.raw_call("run.list").await.unwrap() },
            async {
                let line = next.line().await;
                next.writer
                    .write_all(&reply(&line, &json!({"runs": []})))
                    .await
                    .unwrap();
            }
        );
        assert_eq!(later, json!({"runs": []}));
        connection.close().await.unwrap();
        assert_eq!(next.rest().await, Vec::<String>::new());
    });
}

/// A feed can still hear a credit from a lost call after the Connection
/// has opened its next link. That call's seeds belong only to the old one.
///
/// Covers: story:11-6
#[test]
fn a_new_link_never_gets_a_seed_batch_for_a_lost_feed() {
    use std::future::poll_fn;

    use goodfetch_collie_client::FeedEvent;

    goodfetch_test_support::runtime().block_on(async {
        let (connection, mut peer, mut old) = opened(ConnectTimeout::off()).await;
        let mut feed = connection.feed("run.add_seeds", &json!({"run_id": "nightly"}));
        let sent: Value = serde_json::from_str(&old.line().await).unwrap();
        let FeedEvent::Sent(id) = poll_fn(|cx| feed.poll_event(cx)).await else {
            panic!("expected the feed's sent id");
        };
        assert_eq!(sent["id"], id);
        let credit =
            json!({"jsonrpc": "2.0", "method": "$/credit", "params": {"id": id, "credits": 256}});
        old.writer
            .write_all(format!("{credit}\n").as_bytes())
            .await
            .unwrap();
        drop(old);

        let mut next = peer.accept().await;
        next.greeted().await;
        // A round trip proves that the new writer has taken over.
        let (listed, ()) = tokio::join!(
            async { connection.raw_call("run.list").await.unwrap() },
            async {
                let line = next.line().await;
                next.writer
                    .write_all(&reply(&line, &json!({"runs": []})))
                    .await
                    .unwrap();
            }
        );
        assert_eq!(listed, json!({"runs": []}));
        let FeedEvent::Notified { method, params } = poll_fn(|cx| feed.poll_event(cx)).await else {
            panic!("expected the buffered credit");
        };
        assert_eq!(method, "$/credit");
        assert_eq!(params, credit["params"]);
        feed.notify("$/seeds", &json!({"id": id, "seeds": [], "end": true}))
            .unwrap();
        let FeedEvent::Finished(Err(error)) = poll_fn(|cx| feed.poll_event(cx)).await else {
            panic!("expected the feed to lose its call");
        };
        assert_eq!(error.code(), ErrorCode::CONNECTION_LOST);
        drop(feed);
        connection.close().await.unwrap();
        assert_eq!(next.rest().await, Vec::<String>::new());
    });
}

/// Both streams still have the first link's sent id to read. Only
/// the first was sent again. Its credit must precede its cancellation,
/// and no credit for the other stream belongs on the new link.
///
/// Covers: `story:11-6`
#[rstest::rstest]
#[case::queued("run.records", json!({"run_id": "nightly", "dataset": "products"}), "$/record", None)]
#[case::lost("page.on", json!({"page_id": "page-1", "event": "console"}), "$/events", Some(ErrorCode::CONNECTION_LOST))]
fn a_new_link_only_gets_credits_for_streams_sent_on_it(
    #[case] method: &str,
    #[case] params: Value,
    #[case] item: &'static str,
    #[case] failure: Option<ErrorCode>,
) {
    goodfetch_test_support::runtime().block_on(async {
        let (connection, mut peer, mut old) = opened(ConnectTimeout::off()).await;
        let mut first = connection.stream::<Value>(
            "run.records",
            &json!({"run_id": "nightly", "dataset": "orders"}),
            "$/record",
        );
        let mut other = connection.stream::<Value>(method, &params, item);
        let original = old.line().await;
        old.line().await;
        drop(old);
        let mut next = peer.accept().await;
        let greeting = next.line().await;
        let mut answer = said();
        answer["max_calls_in_flight"] = json!(1);
        next.writer
            .write_all(&reply(&greeting, &answer))
            .await
            .unwrap();
        assert_eq!(next.line().await, original);

        // Take both sent ids and drop the readers without yielding.
        tokio::select! {
            biased;
            result = first.next() => panic!("unexpected item {result:?}"),
            () = std::future::ready(()) => {}
        }
        let ended = tokio::select! {
            biased;
            result = other.next() => Some(result.unwrap().unwrap_err().code()),
            () = std::future::ready(()) => None,
        };
        assert_eq!(ended, failure);
        drop(other);
        drop(first);
        connection.close().await.unwrap();

        let sent: Value = serde_json::from_str(&original).unwrap();
        let notes: Vec<Value> = next
            .rest()
            .await
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            notes,
            [
                json!({"jsonrpc": "2.0", "method": "$/credit", "params": {"id": sent["id"], "credits": RECORD_CREDITS}}),
                json!({"jsonrpc": "2.0", "method": "$/cancel", "params": {"id": sent["id"]}}),
            ]
        );
    });
}

/// The first link stops answering while a read fills its input. Even
/// if the peer keeps that input open and unread, the new link can send
/// the read again and closing the Connection leaves no writer behind.
///
/// Covers: `story:11-6`
#[test]
fn a_reconnected_connection_closes_with_a_partial_write_on_the_old_link() {
    goodfetch_test_support::runtime().block_on(async {
        let (connection, mut peer, mut old) = opened(ConnectTimeout::off()).await;
        let read = connection
            .raw_call("run.list")
            .params(json!({"large": "x".repeat(100 * 1024)}));
        let (result, next) = tokio::join!(read, async {
            // Only a prefix of this request fits the 64 KiB link.
            assert_ne!(old.lines.get_mut().fill_buf().await.unwrap(), b"");
            old.writer.shutdown().await.unwrap();
            let mut next = peer.accept().await;
            next.greeted().await;
            let resent = next.line().await;
            next.writer
                .write_all(&reply(&resent, &json!({"runs": []})))
                .await
                .unwrap();
            next
        });
        assert_eq!(result.unwrap(), json!({"runs": []}));
        tokio::time::timeout(Duration::from_secs(5), connection.close())
            .await
            .expect("the Connection did not retire the old link's writer")
            .unwrap();
        assert_eq!(next.rest().await, Vec::<String>::new());
        let mut partial = Vec::new();
        old.lines.get_mut().read_to_end(&mut partial).await.unwrap();
        assert!(!partial.contains(&b'\n'));
    });
}

/// While the new link's engine does not answer `hello`, a call waits for
/// it within its own timeout, whoever kept it: the read in flight at the
/// drop, whose timeout the engine kept, and the call made meanwhile each
/// fail unsent with `deadline_exceeded`, waiting for `hello`.
///
/// Covers: `story:11-6`, `error:deadline_exceeded`
#[test]
fn a_call_waiting_for_a_new_link_fails_past_its_own_timeout() {
    let runtime = goodfetch_test_support::runtime();

    let failed = runtime.block_on(async {
        let (connection, mut peer, mut link) = opened(ConnectTimeout::off()).await;
        let in_flight = connection
            .raw_call("run.list")
            .timeout(Duration::from_secs(3));
        let (in_flight, (made, _unanswered)) = tokio::join!(in_flight, async {
            link.line().await;
            drop(link);
            let unanswered = peer.accept().await;
            let made = connection
                .call::<Value>("run.list", &json!({}))
                .timeout(Duration::from_secs(1))
                .await;
            (made, unanswered)
        });
        connection.close().await.unwrap();
        [in_flight.map(drop), made.map(drop)]
    });

    let read = failed.map(|failed| {
        let failure = failed.unwrap_err();
        let details: DeadlineExceededDetails = failure.details().unwrap();
        (
            failure.code(),
            details.waited_for,
            details.limit.key,
            details.limit.value,
        )
    });
    assert_eq!(
        read,
        [3000, 1000].map(|millis| (
            ErrorCode::DEADLINE_EXCEEDED,
            WaitedFor::HELLO,
            "timeout".to_owned(),
            json!(millis),
        ))
    );
}

/// A page's listener, whose events no new link resumes after, fails with
/// `connection_lost` once the link drops, and the new link is never sent
/// it.
///
/// Covers: `story:11-6`, `error:connection_lost`
#[test]
fn a_dropped_link_loses_a_page_listener() {
    let runtime = goodfetch_test_support::runtime();

    let (lost, resent) = runtime.block_on(async {
        let (connection, mut peer, mut link) = opened(ConnectTimeout::off()).await;
        let mut console = connection.stream::<Value>(
            "page.on",
            &json!({"page_id": "page-1", "event": "console"}),
            "$/events",
        );
        let (lost, ()) = tokio::join!(console.next(), async move {
            // The call, then its credits.
            link.line().await;
            link.line().await;
            drop(link);
        });
        let mut relinked = peer.accept().await;
        relinked.greeted().await;
        connection.close().await.unwrap();
        (lost.unwrap().unwrap_err(), relinked.rest().await)
    });

    assert_eq!(
        (lost.code(), lost.operation(), resent),
        (ErrorCode::CONNECTION_LOST, Some("page.on"), Vec::new()),
        "{lost:?}"
    );
}

/// Dropping a selected Run's start reply across a reconnect preserves its
/// planned Run ID and explicit `Uncertain` outcome with ZERO automatic
/// transport replay, while ordinary single `connection.start()` still replays
/// unchanged (#4832 AC2, AC4).
#[test]
fn selected_start_dropped_reply_preserves_uncertainty_without_replay_on_reconnect() {
    use goodfetch_collie_client::{
        RunSelection, SelectedRunSpec, StartRunOutcome, StartSelectionOptions,
    };
    use goodfetch_protocol::run::RunId;

    let runtime = goodfetch_test_support::runtime();

    let (selected_wire_starts, single_wire_starts, reconciled_ok) = runtime.block_on(async {
        let (connection, mut peer, mut link1) = opened(ConnectTimeout::off()).await;

        let mut selection = RunSelection::new();
        selection.add(SelectedRunSpec::run().label("ok-before-drop"));
        selection.add(SelectedRunSpec::run().label("lost-reply"));
        let review = selection.review();
        let planned_0 = review.planned()[0].run_id.clone();
        let planned_1 = review.planned()[1].run_id.clone();

        let (outcomes, (mut link2, mut peer)) = tokio::join!(
            connection.start_selection(&selection, &review, StartSelectionOptions::new()),
            async move {
                // Entry 0 arrives and succeeds on link 1.
                let start0 = link1.line().await;
                let req0: Value = serde_json::from_str(&start0).unwrap();
                assert_eq!(req0["method"], "run.start");
                assert_eq!(req0["params"]["run_id"], planned_0.as_str());
                link1
                    .writer
                    .write_all(&reply(
                        &start0,
                        &json!({
                            "run_id": planned_0.as_str(),
                            "started_as": "new",
                            "lifecycle": "running",
                            "needs": "collie",
                        }),
                    ))
                    .await
                    .unwrap();

                // Entry 1 arrives on link 1; drop the link WITHOUT replying!
                let start1 = link1.line().await;
                let req1: Value = serde_json::from_str(&start1).unwrap();
                assert_eq!(req1["method"], "run.start");
                assert_eq!(req1["params"]["run_id"], planned_1.as_str());
                drop(link1);

                // Reconnect on link 2; greet and serve reconciliation read.
                let mut next = peer.accept().await;
                next.greeted().await;
                (next, peer)
            }
        );

        let outcomes = outcomes.unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(matches!(
            &outcomes[0],
            StartRunOutcome::Started { run_id, .. } if run_id == &review.planned()[0].run_id
        ));
        match &outcomes[1] {
            StartRunOutcome::Uncertain {
                position,
                run_id,
                error,
            } => {
                assert_eq!(*position, 1);
                assert_eq!(run_id, &review.planned()[1].run_id);
                assert_eq!(error.code(), ErrorCode::CONNECTION_LOST);
            }
            other => panic!("expected Uncertain for dropped reply, got {other:?}"),
        }

        // Reconcile through an authorized read (`RunView::report`) on link 2,
        // and verify link 2 received ZERO replayed `run.start` for entry 1!
        let view = connection.open_run(&review.planned()[1].run_id).unwrap();
        let planned_1_for_peer = review.planned()[1].run_id.as_str().to_owned();
        let (report_res, (replayed_selected, mut link2)) = tokio::join!(view.report(), async move {
            let mut replayed = 0_usize;
            loop {
                let line = link2.line().await;
                let req: Value = serde_json::from_str(&line).unwrap();
                match req["method"].as_str().unwrap_or_default() {
                    "run.start" => {
                        replayed += 1;
                    }
                    "run.report" => {
                        assert_eq!(req["params"]["run_id"], planned_1_for_peer);
                        link2
                            .writer
                            .write_all(&reply(
                                &line,
                                &json!({
                                    "run_id": planned_1_for_peer,
                                    "lifecycle": "finished",
                                    "verdict": "verified",
                                    "completeness": "complete",
                                    "started_at": "2026-01-01T00:00:00Z",
                                    "ended_at": "2026-01-01T00:00:01Z",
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
                        break;
                    }
                    _ => {
                        link2
                            .writer
                            .write_all(&reply(&line, &json!({})))
                            .await
                            .unwrap();
                    }
                }
            }
            (replayed, link2)
        });
        let reconciled_ok = report_res.is_ok();
        view.close();

        // Also verify ordinary single `connection.start()` still replays on reconnect!
        let single_id = RunId::parse("ordinary-single-start").unwrap();
        let (single_res, (single_count, mut link3)) = tokio::join!(
            connection.start().run_id(&single_id),
            async move {
                let first = link2.line().await;
                let req: Value = serde_json::from_str(&first).unwrap();
                assert_eq!(req["method"], "run.start");
                assert_eq!(req["params"]["run_id"], "ordinary-single-start");
                drop(link2);

                let mut link3 = peer.accept().await;
                link3.greeted().await;
                let second = link3.line().await;
                let req2: Value = serde_json::from_str(&second).unwrap();
                assert_eq!(req2["method"], "run.start");
                assert_eq!(req2["params"]["run_id"], "ordinary-single-start");
                link3
                    .writer
                    .write_all(&reply(
                        &second,
                        &json!({
                            "run_id": "ordinary-single-start",
                            "started_as": "new",
                            "lifecycle": "running",
                            "needs": "collie",
                        }),
                    ))
                    .await
                    .unwrap();
                (2_usize, link3)
            }
        );
        let single_run = single_res.unwrap();
        drop(single_run);
        drop(outcomes);
        let (close_res, ()) = tokio::join!(connection.close(), async move {
            while let Some(line) = link3.lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                if req.get("id").is_some() {
                    let _ = link3.writer.write_all(&reply(&line, &json!({}))).await;
                }
            }
        });
        close_res.unwrap();

        (1 + replayed_selected, single_count, reconciled_ok)
    });

    assert_eq!(
        selected_wire_starts, 1,
        "selected start must hit the wire exactly once with zero automatic replay across reconnect"
    );
    assert_eq!(
        single_wire_starts, 2,
        "ordinary single start keeps existing reconnect replay unchanged"
    );
    assert!(reconciled_ok);
}

/// Opening a remote Daemon Connection with a `rest()`-reduced `ConnectTimeout`
/// configures post-open `Relinking` with the full configured duration, not the
/// remaining sliver from opening.
///
/// Covers: `setting:timeout.connect`
#[test]
fn rest_reduced_connect_timeout_keeps_full_configured_duration_for_post_open_reconnect() {
    let runtime = goodfetch_test_support::runtime();

    let answer = runtime.block_on(async {
        let reduced = ConnectTimeout::project(Duration::from_secs(10))
            .rest(Duration::from_secs(9))
            .unwrap();
        let (connection, mut peer, mut old) = opened(reduced).await;
        let read = connection.raw_call("run.list");
        let (answer, ()) = tokio::join!(read, async {
            old.line().await;
            drop(old);
            let mut next = peer.accept().await;
            let greeting = next.line().await;
            // Exceed the 1 s opening remainder while staying well inside the
            // full 10 s configured `timeout.connect`.
            tokio::time::sleep(Duration::from_secs(3)).await;
            next.writer
                .write_all(&reply(&greeting, &said()))
                .await
                .unwrap();
            let resent = next.line().await;
            next.writer
                .write_all(&reply(&resent, &json!({"runs": []})))
                .await
                .unwrap();
            drop(next);
        });
        connection.close().await.unwrap();
        answer
    });

    assert_eq!(answer.unwrap(), json!({"runs": []}));
}
