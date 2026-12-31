//! A browser played in process for the tests of the driver and of the
//! page's parts it drives: the other end of an
//! in-process pipe to a real `goodfetch_cdp::Connection`, which reads the
//! client's commands and writes the browser's messages in the order its
//! pipe delivers them, several in one write when the order under test is
//! the one the connection's driver reads them in.

use goodfetch_cdp::{Connection, Driver, Framer};
use goodfetch_counted_work::CountedWork;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};

/// The page's session.
pub(crate) const SESSION: &str = "page";

/// The page's main frame.
pub(crate) const FRAME: &str = "main";

/// The client's connection, and its driver, whose browser is played.
pub(crate) type Client = (
    Connection,
    Driver<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>,
);

/// The played browser's end of the pipe.
pub(crate) struct Played {
    pipe: DuplexStream,
    framer: Framer,
}

/// A connection to a browser that `Played` plays.
pub(crate) fn connected() -> (Client, Played) {
    connected_on(&CountedWork::default())
}

/// A connection to a browser that `Played` plays, whose work `work` counts.
pub(crate) fn connected_on(work: &CountedWork) -> (Client, Played) {
    let (client, browser) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    (
        Connection::new(reader, writer, work.clone(), None),
        Played {
            pipe: browser,
            framer: Framer::default(),
        },
    )
}

/// One message as the browser's pipe frames it: JSON, then a NUL byte.
fn framed(message: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(message).expect("invariant: a JSON value serializes");
    bytes.push(0);
    bytes
}

/// The page's event `method`, with its `params`.
pub(crate) fn event(method: &str, params: Value) -> Value {
    let mut event = json!({ "method": method, "sessionId": SESSION });
    event["params"] = params;
    event
}

/// The answer to `command`, its `result`.
pub(crate) fn answer(command: &Value, result: Value) -> Value {
    let mut answer = json!({ "id": command["id"], "sessionId": SESSION });
    answer["result"] = result;
    answer
}

impl Played {
    /// The next command the client wrote.
    pub(crate) async fn command(&mut self) -> Value {
        loop {
            if let Some(bytes) = self
                .framer
                .next_frame()
                .expect("invariant: the client's frames fit")
            {
                return serde_json::from_slice(&bytes).expect("invariant: the client writes JSON");
            }
            let mut buffer = vec![0; 4096];
            let count = self
                .pipe
                .read(&mut buffer)
                .await
                .expect("invariant: the pipe reads");
            assert_ne!(count, 0, "the client closed its end before a command");
            self.framer.push(&buffer[..count]);
        }
    }

    /// Writes `messages` in one write, so that the client's driver reads
    /// them together; `false` once the client closed its end.
    pub(crate) async fn send(&mut self, messages: &[Value]) -> bool {
        let bytes: Vec<u8> = messages.iter().flat_map(framed).collect();
        self.pipe.write_all(&bytes).await.is_ok()
    }

    /// Holds the pipe open until the client closed its end, as a browser
    /// keeps it, leaving what the client writes meanwhile unanswered.
    pub(crate) async fn hold(mut self) {
        let mut buffer = vec![0; 4096];
        while self
            .pipe
            .read(&mut buffer)
            .await
            .is_ok_and(|count| count > 0)
        {}
    }
}

use std::sync::Arc;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{browser, target};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_protocol::settings::{
    TIMEOUT_ACTION, TIMEOUT_CLOSE, TIMEOUT_LAUNCH, TIMEOUT_NAVIGATION,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::popups::SessionKey;
use super::{
    AttachedTarget, Browser, BrowserBuild, BrowserId, BrowserOwnership, BrowserShared, Deadlines,
    GpcDelivery, PageDriver, SessionEgress,
};
use crate::proxy::SessionProxy;

impl AttachedTarget {
    pub(crate) fn played(
        browser_id: BrowserId,
        session: TargetSession,
        context: browser::BrowserContextID,
        target_id: target::TargetID,
    ) -> Self {
        Self::new(browser_id, session, context, target_id)
    }
}

impl Browser {
    /// A browser no Run holds, over `connection`, under the timeouts'
    /// declared defaults, as a test plays one in process.
    pub(super) fn played(connection: Connection) -> Self {
        Self::played_on(connection, CountedWork::default())
    }

    /// As [`Self::played`], sharing `work` with the played connection so
    /// `PageDriver::work` sees CDP-layer counts alongside page-layer counts.
    pub(super) fn played_on(connection: Connection, work: CountedWork) -> Self {
        Self::new(BrowserShared {
            id: BrowserId::next(),
            connection,
            exit: watch::channel(None).1,
            executable: "played".to_owned(),
            identity: None,
            product: None,
            process: None,
            closing: CancellationToken::new(),
            launched: true,
            ownership: BrowserOwnership::Exclusive,
            default_context: false,
            local_cdp: false,
            build: BrowserBuild::Full,
            gpc_delivery: GpcDelivery::Native,
            state: Arc::default(),
            root_fell_behind: CancellationToken::new(),
            deadlines: Arc::new(Deadlines {
                launch: Deadline::declared(&TIMEOUT_LAUNCH),
                navigation: Deadline::declared(&TIMEOUT_NAVIGATION),
                action: Deadline::declared(&TIMEOUT_ACTION),
                close: Deadline::declared(&TIMEOUT_CLOSE),
            }),
            clock: Clock::system(),
            work,
        })
    }

    /// Replaces this test browser's clock (e.g. with a paused test [`Clock`]).
    pub(super) fn with_clock(mut self, clock: Clock) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: test browser clock is set before the handle is shared")
            .clock = clock;
        self
    }
}

impl PageDriver {
    /// The driver of the page whose session is [`SESSION`] and main
    /// frame [`FRAME`], in a browser no Run holds, over
    /// `connection`, as a test plays one in process: its reader is read
    /// once the test runs [`PageDriver::reading`].
    pub(crate) fn played(connection: Connection) -> Self {
        Self::played_on(connection, CountedWork::default())
    }

    /// As [`Self::played`], sharing `work` with the played connection.
    pub(crate) fn played_on(connection: Connection, work: CountedWork) -> Self {
        let browser = Browser::played_on(connection, work);
        let session = TargetSession(SESSION.to_owned());
        Self::new(
            browser,
            session,
            SessionEgress::default(),
            "context".to_owned(),
            FRAME.to_owned(),
            SessionKey(0),
        )
    }

    /// Attaches `proxy` to this played test driver's Session egress.
    pub(crate) fn with_proxy(mut self, proxy: Arc<SessionProxy>) -> Self {
        Arc::make_mut(&mut self.shared).egress.proxy = Some(proxy);
        self
    }
}
