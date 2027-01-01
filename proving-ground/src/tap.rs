//! What a connection's bytes say, read as they cross it, without changing
//! one: [`Wire`] sits on the socket, below TLS, and counts every byte and
//! reads the `ClientHello`; [`Tap`] sits on the plain text, above TLS, and
//! reads each request and answer as framed, HTTP/1.1 or HTTP/2 as the
//! connection's first bytes say, for the observations. A parser that meets
//! bytes it cannot read stops reading that connection, which goes on being
//! served and counted.

mod chunked;
mod http1;
mod http2;

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::client_hello;
use crate::observation::{ByteCount, Connection, WriteTime};

/// The most bytes read for a `ClientHello` before giving up on it.
const CLIENT_HELLO_LIMIT: usize = 64 * 1024;

/// The socket's bytes, counted, with the `ClientHello` read from the first
/// ones of a TLS connection.
pub(crate) struct Wire<S> {
    inner: S,
    connection: Arc<Connection>,
    /// The bytes read so far while the `ClientHello` is incomplete.
    client_hello: Option<Vec<u8>>,
}

impl<S> Wire<S> {
    /// Counts `inner`'s bytes for `connection`, reading a `ClientHello` first
    /// when `tls`.
    pub(crate) fn new(inner: S, connection: Arc<Connection>, tls: bool) -> Self {
        Self {
            inner,
            connection,
            client_hello: tls.then(Vec::new),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Wire<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(context, buffer))?;
        let read = &buffer.filled()[before..];
        this.connection.wire(ByteCount {
            received: read.len() as u64,
            sent: 0,
        });
        if let Some(captured) = &mut this.client_hello {
            captured.extend_from_slice(read);
            match client_hello::parse(captured) {
                Ok(Some(hello)) => {
                    this.connection.client_hello(hello);
                    this.client_hello = None;
                }
                Ok(None) if captured.len() < CLIENT_HELLO_LIMIT && !read.is_empty() => {}
                _ => this.client_hello = None,
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Wire<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let written = ready!(Pin::new(&mut this.inner).poll_write(context, buffer))?;
        this.connection.wire(ByteCount {
            received: 0,
            sent: written as u64,
        });
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(context)
    }
}

/// The plain text of a connection, read for its requests and answers.
pub(crate) struct Tap<S> {
    inner: S,
    connection: Arc<Connection>,
    parser: Parser,
}

/// The HTTP/2 connection preface (RFC 9113, section 3.4).
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

enum Parser {
    /// The first bytes, until they show the preface or not.
    Detecting(Vec<u8>),
    Http1(http1::Exchange),
    Http2(Box<http2::Exchange>),
}

impl<S> Tap<S> {
    pub(crate) fn new(inner: S, connection: Arc<Connection>) -> Self {
        Self {
            inner,
            connection,
            parser: Parser::Detecting(Vec::new()),
        }
    }
}

impl Parser {
    fn received(&mut self, connection: &Connection, bytes: &[u8]) {
        if let Self::Detecting(first) = self {
            first.extend_from_slice(bytes);
            let compared = first.len().min(PREFACE.len());
            if first[..compared] == PREFACE[..compared] && first.len() < PREFACE.len() {
                return;
            }
            let first = std::mem::take(first);
            if first.starts_with(PREFACE) {
                let mut exchange = Box::new(http2::Exchange::new());
                exchange.received(connection, &first[PREFACE.len()..]);
                *self = Self::Http2(exchange);
            } else {
                let mut exchange = http1::Exchange::default();
                exchange.received(connection, &first);
                *self = Self::Http1(exchange);
            }
            return;
        }
        match self {
            Self::Http1(exchange) => exchange.received(connection, bytes),
            Self::Http2(exchange) => exchange.received(connection, bytes),
            Self::Detecting(_) => {}
        }
    }

    fn sent(&mut self, connection: &Connection, bytes: &[u8], at: WriteTime) {
        match self {
            Self::Http1(exchange) => exchange.sent(connection, bytes, at),
            Self::Http2(exchange) => exchange.sent(connection, bytes, at),
            // Nothing is answered before the first bytes are read.
            Self::Detecting(_) => {}
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tap<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(context, buffer))?;
        this.parser
            .received(&this.connection, &buffer.filled()[before..]);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tap<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // A peer can receive the answer and send its next request on
        // another connection before poll_write returns. Timestamp each
        // attempt here and parse only the bytes the transport accepted.
        let _poll = this.connection.begin_write();
        let at = this.connection.write_time();
        let written = ready!(Pin::new(&mut this.inner).poll_write(context, buffer))?;
        this.parser.sent(&this.connection, &buffer[..written], at);
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(context)
    }
}

/// Splits `bytes` at `at`, or takes them all.
fn split(bytes: &[u8], at: usize) -> (&[u8], &[u8]) {
    bytes.split_at(at.min(bytes.len()))
}

/// Header values and names as text, any invalid UTF-8 replaced.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    use goodfetch_test_support::ReceivedRequests;
    use proptest::prelude::*;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

    use super::*;
    use crate::observation::{ObservationMode, Observations};

    const ORDER: &[u8] = b"POST /orders HTTP/1.1\r\nHost: catalog.test\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nab=c\r\n0\r\n\r\n";
    const PAGE: &[u8] = b"GET /catalog/1 HTTP/1.1\r\nHost: catalog.test\r\n\r\n";
    const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
    const NOT_FOUND: &[u8] = b"HTTP/1.1 404 Not Found\r\ncontent-length: 5\r\n\r\nnope!";
    const FOUND: &[u8] =
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
    const ROBOTS: &[u8] = b"GET /robots.txt HTTP/1.1\r\nHost: catalog.test\r\n\r\n";
    // Preface, SETTINGS and a HEADERS frame for GET http://catalog.test/robots.txt.
    const H2_ROBOTS: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\
        \x00\x00\x00\x04\x00\x00\x00\x00\x00\
        \x00\x00\x1d\x01\x05\x00\x00\x00\x01\x82\x86\x04\x0b/robots.txt\x01\x0ccatalog.test";
    // Stream 1 ends with a HEADERS frame carrying the indexed 200 status.
    const H2_OK: &[u8] = b"\x00\x00\x01\x01\x05\x00\x00\x00\x01\x88";

    fn immediate<T>(operation: impl Future<Output = io::Result<T>>) -> T {
        let Poll::Ready(result) = pin!(operation).poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("the in-memory operation blocked");
        };
        result.unwrap()
    }

    fn connect(observations: &Arc<Observations>, port: u16) -> Arc<Connection> {
        observations.connection(([127, 0, 0, 1], port).into(), ([127, 0, 0, 1], 8080).into())
    }

    fn policy_request(
        request: &[u8],
        capacity: usize,
    ) -> (Arc<Observations>, Tap<DuplexStream>, DuplexStream) {
        let observations = Arc::new(Observations::with_mode(
            BTreeMap::from([("catalog.test".to_owned(), None)]),
            ObservationMode::Full,
        ));
        let (mut client, socket) = duplex(capacity);
        let mut policy = Tap::new(socket, connect(&observations, 50000));
        immediate(client.write_all(request));
        immediate(policy.read_exact(&mut vec![0; request.len()]));
        (observations, policy, client)
    }

    /// Once the socket accepts the policy, a client on another worker can
    /// issue its next request before the original write returns to the tap.
    struct FetchPage(Arc<Connection>);

    impl Wake for FetchPage {
        fn wake(self: Arc<Self>) {
            let mut page = Tap::new(PAGE, Arc::clone(&self.0));
            immediate(page.read_exact(&mut [0; PAGE.len()]));
        }
    }

    #[rstest::rstest]
    #[case::http1(ROBOTS, FOUND)]
    #[case::http2(H2_ROBOTS, H2_OK)]
    fn policy_answer_precedes_the_page_it_releases_on_another_connection(
        #[case] request: &[u8],
        #[case] answer: &[u8],
    ) {
        let (observations, mut policy, mut client) = policy_request(request, 1024);
        let waker = Waker::from(Arc::new(FetchPage(connect(&observations, 50001))));
        let mut cx = Context::from_waker(&waker);
        assert!(pin!(client.read(&mut [0])).poll(&mut cx).is_pending());

        immediate(policy.write_all(answer));

        let log = ReceivedRequests::of(&serde_json::from_slice(&observations.document()).unwrap());
        let mut requests = log.every();
        let robots = requests.next().unwrap();
        let page = requests.next().unwrap();
        let answered = robots.timing.answered_microseconds.unwrap();
        let arrived = page.timing.arrived_microseconds;
        assert_eq!(robots.target, "/robots.txt");
        assert_eq!(robots.status, Some(200));
        assert_eq!(page.target, "/catalog/1");
        assert!(
            answered <= arrived,
            "robots answered at {answered}, page arrived at {arrived}"
        );
        assert_eq!(
            robots.next_request.as_ref().unwrap()["after_microseconds"],
            arrived - answered
        );
    }

    #[test]
    fn a_late_reply_after_reset_cannot_complete_the_next_request() {
        let (observations, mut previous, _reader) = policy_request(ROBOTS, 1024);
        observations.reset();
        let (mut client, socket) = duplex(1024);
        let mut current = Tap::new(socket, connect(&observations, 50001));
        immediate(client.write_all(PAGE));
        immediate(current.read_exact(&mut [0; PAGE.len()]));

        immediate(previous.write_all(FOUND));

        let log = ReceivedRequests::of(&serde_json::from_slice(&observations.document()).unwrap());
        let page = log.every().next().unwrap();
        assert_eq!(page.target, "/catalog/1");
        assert_eq!(page.status, None);
        assert_eq!(page.timing.answered_microseconds, None);

        immediate(current.write_all(NOT_FOUND));
        let log = ReceivedRequests::of(&serde_json::from_slice(&observations.document()).unwrap());
        assert_eq!(log.every().next().unwrap().status, Some(404));
    }

    #[test]
    fn a_cancelled_snapshot_cannot_let_the_next_one_miss_an_accepted_write() {
        let (observations, _server, _peer) = policy_request(ROBOTS, 1024);
        let mut cx = Context::from_waker(Waker::noop());
        let first = connect(&observations, 50001).begin_write().unwrap();
        assert!(
            pin!(observations.finish_response_writes())
                .poll(&mut cx)
                .is_pending()
        );
        let mut snapshot = pin!(observations.finish_response_writes());
        assert!(snapshot.as_mut().poll(&mut cx).is_pending());
        let second = connect(&observations, 50002).begin_write().unwrap();
        drop(first);
        assert!(snapshot.as_mut().poll(&mut cx).is_pending());
        let later = connect(&observations, 50003).begin_write().unwrap();
        drop(second);
        assert!(snapshot.poll(&mut cx).is_ready());
        drop(later);
    }

    #[test]
    fn a_partial_policy_head_is_unanswered_when_the_last_write_blocks_then_fails() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 0\r\n\r\n";
        let capacity = head.len() - 1;
        let (observations, mut policy, client) = policy_request(ROBOTS, capacity);
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(immediate(policy.write(head)), capacity);
        let mut last = pin!(policy.write(&head[capacity..]));
        assert!(last.as_mut().poll(&mut cx).is_pending());
        assert!(
            pin!(observations.finish_response_writes())
                .poll(&mut cx)
                .is_ready()
        );

        drop(client);
        assert!(
            matches!(last.poll(&mut cx), Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe)
        );
        assert!(
            pin!(observations.finish_response_writes())
                .poll(&mut cx)
                .is_ready()
        );

        let log = ReceivedRequests::of(&serde_json::from_slice(&observations.document()).unwrap());
        let robots = log.every().next().unwrap();
        assert_eq!(robots.status, None);
        assert_eq!(robots.timing.answered_microseconds, None);
    }

    /// The requests recorded from both requests and their answers, each
    /// direction fed in pieces of the given sizes, then the rest at once.
    fn observe(pieces: &[usize]) -> Value {
        let observations = Arc::new(Observations::with_mode(
            BTreeMap::from([("catalog.test".to_owned(), None)]),
            ObservationMode::Full,
        ));
        let connection = observations.connection(
            "127.0.0.1:50000".parse().unwrap(),
            "127.0.0.1:8080".parse().unwrap(),
        );
        let mut parser = Parser::Detecting(Vec::new());
        let requests = [ORDER, PAGE].concat();
        let answers = [CONTINUE, NOT_FOUND, FOUND].concat();
        let mut rest = requests.as_slice();
        for piece in pieces.iter().copied().chain([usize::MAX]) {
            let (taken, left) = split(rest, piece);
            rest = left;
            parser.received(&connection, taken);
        }
        let mut rest = answers.as_slice();
        for piece in pieces.iter().copied().chain([usize::MAX]) {
            let (taken, left) = split(rest, piece);
            rest = left;
            parser.sent(&connection, taken, connection.write_time());
        }
        let document: Value = serde_json::from_slice(&observations.document()).expect("JSON");
        document["requests"]
            .as_array()
            .expect("requests")
            .iter()
            .map(|request| {
                json!({
                    "method": request["method"],
                    "status": request["status"],
                    "bytes": request["bytes"],
                })
            })
            .collect()
    }

    #[test]
    fn http1_answers_are_matched_to_their_requests_in_order() {
        assert_eq!(
            observe(&[]),
            json!([
                {
                    "method": "POST",
                    "status": 404,
                    "bytes": { "received": ORDER.len(), "sent": CONTINUE.len() + NOT_FOUND.len() },
                },
                {
                    "method": "GET",
                    "status": 200,
                    "bytes": { "received": PAGE.len(), "sent": FOUND.len() },
                },
            ])
        );
    }

    proptest! {
        #[test]
        fn http1_messages_read_the_same_however_their_bytes_are_split(
            pieces in proptest::collection::vec(1usize..48, 0..24)
        ) {
            prop_assert_eq!(observe(&pieces), observe(&[]));
        }
    }
}
