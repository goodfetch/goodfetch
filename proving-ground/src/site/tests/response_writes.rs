//! Observe or reset on a second connection as soon as the client can
//! read a response, before the server's socket write returns to the tap.

use std::pin::{Pin, pin};
use std::task::{Context, Poll, Wake, Waker};

use goodfetch_test_support::ReceivedRequests;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, duplex};

use super::*;
use crate::sync::{AtomicBool, Mutex, Ordering};
use crate::tap::Tap;

const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: 1.catalog.test\r\n\r\n";
const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
// Preface, SETTINGS and a GET / on stream 1, then a 200 ending the stream.
const H2_REQUEST: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\
    \x00\x00\x00\x04\x00\x00\x00\x00\x00\
    \x00\x00\x13\x01\x05\x00\x00\x00\x01\x82\x86\x84\x01\x0e1.catalog.test";
const H2_OK: &[u8] = b"\x00\x00\x01\x01\x05\x00\x00\x00\x01\x88";

struct Client {
    control: Mutex<Pin<Box<dyn Future<Output = Reply> + Send>>>,
    polled: AtomicBool,
}

impl Client {
    fn poll(&self) -> Poll<Reply> {
        self.control
            .lock()
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }
}

impl Wake for Client {
    fn wake(self: Arc<Self>) {
        self.polled.store(true, Ordering::Relaxed);
        assert!(
            self.poll().is_pending(),
            "control request raced ahead of the tap"
        );
    }
}

async fn control(site: Site, method: Method, path: &'static str) -> Reply {
    site.async_reply(
        &method,
        "10.201.1.2:18080",
        path,
        path,
        &HeaderMap::new(),
        &Bytes::new(),
    )
    .await
    .unwrap_or_else(|| send_control(&site, &method, path, Ipv4Addr::LOCALHOST.into()))
}

fn during_write(
    request: &[u8],
    answer: &[u8],
    method: Method,
    path: &'static str,
) -> (Reply, Arc<Observations>) {
    let (site, observations) = test_site(CopyState::Local {
        allowed_reset_peer: None,
    });
    let client = Arc::new(Client {
        control: Mutex::new(Box::pin(control(site, method, path))),
        polled: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&client));
    let mut cx = Context::from_waker(&waker);
    let (mut peer, socket) = duplex(1024);
    let connection = observations.connection(
        ([127, 0, 0, 1], 50000).into(),
        ([127, 0, 0, 1], 18080).into(),
    );
    let mut tap = Tap::new(socket, connection);
    assert!(matches!(
        pin!(peer.write_all(request)).poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        pin!(tap.read_exact(&mut vec![0; request.len()])).poll(&mut cx),
        Poll::Ready(Ok(_))
    ));
    assert!(pin!(peer.read(&mut [0])).poll(&mut cx).is_pending());

    assert!(matches!(
        pin!(tap.write_all(answer)).poll(&mut cx),
        Poll::Ready(Ok(()))
    ));

    assert!(client.polled.load(Ordering::Relaxed));
    let Poll::Ready(reply) = client.poll() else {
        panic!("control request still blocked after the write");
    };
    (reply, observations)
}

#[rstest]
#[case::http1(REQUEST, OK)]
#[case::http2(H2_REQUEST, H2_OK)]
fn snapshot_includes_the_response_that_woke_its_reader(
    #[case] request: &[u8],
    #[case] answer: &[u8],
) {
    let (reply, _) = during_write(request, answer, Method::GET, ROUTES.observations);
    assert_eq!(reply.status, StatusCode::OK);
    let log = ReceivedRequests::of(&serde_json::from_slice(&reply.body).unwrap());
    assert_eq!(log.every().count(), 1);
    let served = log.every().next().unwrap();
    assert_eq!(served.status, Some(200));
    assert!(served.timing.answered_microseconds.is_some());
}

#[rstest]
#[case::delete(Method::DELETE, ROUTES.observations)]
#[case::post(Method::POST, OBSERVATIONS_RESET_ROUTE)]
fn reset_waits_for_the_write_that_woke_its_caller(
    #[case] method: Method,
    #[case] path: &'static str,
) {
    let (reply, observations) = during_write(REQUEST, OK, method, path);
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let log = ReceivedRequests::of(&serde_json::from_slice(&observations.document()).unwrap());
    assert_eq!(log.every().count(), 0);
}
