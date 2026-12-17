//! A Page's navigations (ADR 0146): each runs as a task of the Page's
//! owner, which answers its caller, so a navigation the Page's close
//! catches ends with it and raises `closed`. One goes to a URL, reloads
//! the page's document or steps in its history, and waits until its
//! document reaches the state the call names, through the primitives of
//! the CDP module; its end is then read as the site sent it, the
//! Session's proxy and egress relay told apart from the site. Its
//! document's encoding (`document.characterSet`) is read inside
//! `recovery`'s composed detection read (ADR 0119, ADR 0140's C4, #3239).
//! The back/forward cache is off at launch, so going back or forward always
//! loads its document again (ADR 0121).
//!
//! A navigation takes no turn among the locator actions, so that a later
//! one supersedes it; a guard's world it leaves behind is made again in
//! the next document when the browser no longer knows it.

use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::tls::CertificateInvalid;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::{
    PAGE_GO_BACK, PAGE_GO_FORWARD, PAGE_GOTO, PAGE_RELOAD, PageResponse, WaitUntil,
};
use tracing::Instrument as _;

use crate::cdp::driver::PageDriver;
use crate::cdp::driver::navigation::{Arrived, Ended};
use crate::cdp::{CdpPage, Going};
use crate::egress_relay::EgressRelay;
use crate::errors::{
    self, Call, interrupted, network_error, renderer_crashed, too_many_redirects, truncated,
};
use crate::page_owner::PageOwner;
use crate::proxy::{PROXY_STATUS, Party, party, proxy_error};

/// Where a navigation goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Destination<'a> {
    /// To a URL.
    Url(&'a str),
    /// To the page's document again.
    Reload,
    /// To the previous entry of the page's history.
    Back,
    /// To the next entry of the page's history.
    Forward,
}

impl Destination<'_> {
    /// The operation that navigates there, which a page's span records.
    pub(crate) fn operation(self) -> &'static str {
        match self {
            Self::Url(_) => PAGE_GOTO.name,
            Self::Reload => PAGE_RELOAD.name,
            Self::Back => PAGE_GO_BACK.name,
            Self::Forward => PAGE_GO_FORWARD.name,
        }
    }

    /// The same destination, owned by the task that goes there.
    fn owned(self) -> To {
        match self {
            Self::Url(url) => To::Url(url.to_owned()),
            Self::Reload => To::Offset(0),
            Self::Back => To::Offset(-1),
            Self::Forward => To::Offset(1),
        }
    }
}

/// Where a navigation goes, as its task holds it.
enum To {
    /// To a URL.
    Url(String),
    /// To the entry this many steps away in the page's history: the
    /// current one again for 0.
    Offset(i64),
}

/// Where a navigation arrived, together with whether its document's decoded
/// encoding (`document.characterSet`) should be read in `recovery`'s
/// composed detection read (false at `WaitUntil::Commit` or when
/// interception stopped the navigation before a document existed).
pub(crate) struct NavigationArrived {
    pub(crate) arrived: Arrived,
    pub(crate) read_encoding: bool,
}

/// Navigates the page `page` drives, whose owner is `owner`, to
/// `destination`, and waits until its document reaches the state
/// `wait_until` names, within `deadline`, answering where it arrived: the
/// document's response (whose encoding `recovery`'s composed detection read
/// fills once `read_encoding` is true); none for a navigation within the
/// document, to a URL no server answers, or to a history entry the page
/// does not have; or the file the browser downloads instead.
///
/// # Errors
///
/// The navigation's own, such as `navigation_failed` or
/// `deadline_exceeded`; `closed` once the Page's owner has gone, as when
/// the page closes during it.
///
/// # Cancel safety
///
/// Dropping the future leaves the navigation to go on in the browser.
pub(crate) async fn navigate(
    owner: &PageOwner,
    page: PageDriver,
    destination: Destination<'_>,
    wait_until: WaitUntil,
    deadline: Option<Deadline>,
) -> Result<NavigationArrived, CallError> {
    let navigation = Navigating {
        page,
        wait_until,
        deadline,
    };
    let to = destination.owned();
    // Boxed, so the futures of the calls that wait for it stay small.
    let work =
        Box::pin(async move { navigation.go(to).await }.instrument(tracing::Span::current()));
    owner.navigation(work).await
}

/// Navigates the page `page` drives, whose owner is `owner`, to the
/// already-resolved history entry `going` without querying navigation
/// history a second time (ADRs 0140 and 0146).
///
/// # Errors
///
/// Same as [`navigate`].
///
/// # Cancel safety
///
/// Dropping the future leaves the navigation to go on in the browser.
pub(crate) async fn navigate_going(
    owner: &PageOwner,
    page: PageDriver,
    going: Going,
    wait_until: WaitUntil,
    deadline: Option<Deadline>,
) -> Result<NavigationArrived, CallError> {
    let navigation = Navigating {
        page,
        wait_until,
        deadline,
    };
    let work = Box::pin(
        async move { navigation.go_resolved(going).await }.instrument(tracing::Span::current()),
    );
    owner.navigation(work).await
}

/// One navigation of a page, as its owner's task runs it.
struct Navigating {
    page: PageDriver,
    wait_until: WaitUntil,
    deadline: Option<Deadline>,
}

impl Navigating {
    /// Goes `to` its destination, and answers where it arrived.
    async fn go(self, to: To) -> Result<NavigationArrived, CallError> {
        let going = match to {
            To::Url(url) => Going::to(&url),
            To::Offset(offset) => match CdpPage::of(&self.page).history_entry(offset).await? {
                Some(going) => going,
                None => {
                    return Ok(NavigationArrived {
                        arrived: Arrived::Document(None),
                        read_encoding: false,
                    });
                }
            },
        };
        self.go_resolved(going).await
    }

    /// Executes a navigation to the resolved destination `going`.
    async fn go_resolved(self, going: Going) -> Result<NavigationArrived, CallError> {
        let cdp = CdpPage::of(&self.page);
        let url = going.url().to_owned();
        let call = Call::Navigation { url: url.clone() };
        // The relay's refusals from here on are this navigation's to raise.
        let relay_mark = self.page.relay().map(EgressRelay::mark);
        let mut events = cdp.navigation_events();
        let superseded = self.page.navigation_started();
        let waiting = self.page.navigation_waiting(self.deadline.as_ref());
        let followed = self
            .page
            .within(
                self.deadline.as_ref(),
                waited_for(self.wait_until),
                // Boxed: the deadline that leaves out permit waits keeps it
                // in its own state across its sleeps.
                Box::pin(cdp.navigate(&going, &mut events, (&call, self.wait_until), &superseded)),
            )
            .await;
        // No later command waits on a subscription nobody reads.
        drop((waiting, events));
        let (followed, stopped) = self.as_the_site_sent(followed?);
        match followed {
            Ok(Ok(Arrived::Document(Some(doc))))
                if let Some(failed) = self.answered_by_proxy(&url, &doc.response) =>
            {
                Err(failed)
            }
            Ok(Ok(arrived)) => Ok(NavigationArrived {
                read_encoding: matches!(arrived, Arrived::Document(Some(_)))
                    && self.wait_until != WaitUntil::Commit
                    && !stopped,
                arrived,
            }),
            Ok(Err(Ended::Failed(error))) => Err(self.failed(&url, &error, relay_mark).await),
            Ok(Err(Ended::Interrupted)) => Err(interrupted(&url)),
            Ok(Err(Ended::TooManyRedirects(chain))) => Err(too_many_redirects(&url, chain)),
            Ok(Err(Ended::Truncated { received, expected })) => {
                Err(truncated(&url, received, expected))
            }
            Ok(Err(Ended::Crashed)) => Err(renderer_crashed()),
            Err(failed) => Err(failed),
        }
    }

    /// `followed`, a navigation's end, its response holding the site's own
    /// headers where the page's document reader had the browser read it
    /// otherwise (ADR 0119); and whether the reader stopped that navigation
    /// at the interception, the page then holding no document whose
    /// encoding could be read.
    fn as_the_site_sent(
        &self,
        followed: Result<Result<Arrived, Ended>, CallError>,
    ) -> (Result<Result<Arrived, Ended>, CallError>, bool) {
        match followed {
            Ok(Ok(Arrived::Document(Some(mut doc)))) => {
                let site = self
                    .page
                    .reader()
                    .and_then(|reader| reader.site(&doc.response.request_id));
                let stopped = site.as_ref().is_some_and(|site| site.stopped);
                if let Some(site) = site {
                    doc.response.headers = site.headers;
                }
                (Ok(Ok(Arrived::Document(Some(doc)))), stopped)
            }
            other => (other, false),
        }
    }

    /// The error of a navigation to `url` that failed with the browser's
    /// network error `error`, the Session's egress relay standing at
    /// `mark` as it began: the relay's refusal, else the proxy's own
    /// failure, else the site's, named as the browser names it when it
    /// connects itself, since behind the relay it sees only the relay's
    /// answer. A certificate the browser refused is `certificate_invalid`,
    /// named by the relay's own look at it where it can.
    async fn failed(&self, url: &str, error: &NetError, mark: Option<u64>) -> CallError {
        let relayed = self
            .page
            .relay()
            .and_then(|relay| relay.net_error(url, error, mark));
        let error = relayed.as_ref().unwrap_or(error);
        if let Some(refused) = self.refused_by_relay(mark, url) {
            return refused;
        }
        if let Some(failure) = errors::certificate_failure(error) {
            let examined = match self.page.relay() {
                Some(relay) => relay.examine(url).await,
                None => None,
            };
            let host = url::Url::parse(url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_default();
            return examined
                .unwrap_or(CertificateInvalid { host, failure })
                .error();
        }
        self.page
            .proxy()
            .and_then(|proxy| proxy.failure(url, error))
            .unwrap_or_else(|| network_error(url, error.name()))
    }

    /// The egress relay's refusal since `mark`, as it was when the navigation
    /// to `url` began (`egress_refused`, `certificate_*`, or `navigation_failed`
    /// carrying `net::ERR_INVALID_HTTP_RESPONSE` for a malformed response head
    /// rejected before reaching Chromium): the browser reports that refusal
    /// only as a network error.
    fn refused_by_relay(&self, mark: Option<u64>, url: &str) -> Option<CallError> {
        Some(self.page.relay()?.take_refusal(url, Some(mark?))?.error())
    }

    /// `proxy_unavailable` when `response`, the document's response to a
    /// navigation to `url`, is the Session's proxy's own, never the site's
    /// (the proxy-or-site rule).
    fn answered_by_proxy(&self, url: &str, response: &PageResponse) -> Option<CallError> {
        let proxy = self.page.proxy()?;
        let proxy_status = response.headers.get(PROXY_STATUS).map(String::as_str);
        if party(proxy.response(&response.url, proxy_status)) != Party::Proxy {
            return None;
        }
        let error = proxy_status.and_then(proxy_error).unwrap_or_default();
        Some(proxy.answered(url, &error))
    }
}

/// What a navigation that answers at `wait_until` waits for, as its
/// `deadline_exceeded` names it: the state, as the call spells it.
fn waited_for(wait_until: WaitUntil) -> WaitedFor {
    match wait_until {
        WaitUntil::Commit => WaitedFor::COMMIT,
        WaitUntil::DomContentLoaded => WaitedFor::DOM_CONTENT_LOADED,
        WaitUntil::Load => WaitedFor::LOAD,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use data_encoding::BASE64;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::tls::{CertificateExceptions, ClientCertificates, Trust};
    use goodfetch_engine::transport::{self, Network as EngineNetwork};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::page::NAVIGATION_FAILED;
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    use super::{Navigating, To, WaitUntil};
    use crate::cdp::driver::{PageDriver, replay};
    use crate::egress_relay::{EgressRelay, RelayTls, RunPowers};
    use crate::sync::{AtomicUsize, Ordering};

    const BARE_CR_OP: Operation = Operation {
        name: "test.nav_bare_cr",
        description: "Drives live EgressRelay bare-CR refusal with waiting follow-up and Navigating.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    #[expect(
        clippy::disallowed_methods,
        reason = "loopback origin server and test relay client in unit test"
    )]
    #[expect(
        clippy::disallowed_types,
        reason = "loopback origin server and test relay client in unit test"
    )]
    async fn run_bare_cr_op(params: Value, context: CallContext) -> Result<Value, CallError> {
        use tokio::net::{TcpListener, TcpStream};
        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
        let run = context.runs().live(run_id).await.unwrap();
        let session_owner = run.identity.owner().child();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let seen_cookies = Arc::new(crate::sync::Mutex::new(Vec::<String>::new()));
        let s_redirs = Arc::clone(&redirect_hits);
        let s_cookies = Arc::clone(&seen_cookies);
        let origin_server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let raw = String::from_utf8_lossy(&buf[..n]);
                let path = raw
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/");
                if path == "/redirected" {
                    s_redirs.fetch_add(1, Ordering::SeqCst);
                }
                if path == "/control" {
                    for line in raw.lines() {
                        if line.to_ascii_lowercase().starts_with("cookie:") {
                            s_cookies.lock().push(line.to_owned());
                        }
                    }
                }
                let reply: &[u8] = match path {
                    "/bare-cr-cookie" => b"HTTP/1.1 200 OK\r\nX-Note: one\rSet-Cookie: injected=1; Path=/\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil",
                    "/bare-cr-redirect" => b"HTTP/1.1 302 Found\r\nX-Note: one\rLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "/control" => b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ncontrol",
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                };
                let _ = sock.write_all(reply).await;
                let _ = sock.shutdown().await;
            }
        });

        let relay = EgressRelay::open(
            RunPowers {
                identity: run.identity.starting_on(&session_owner),
                trace: run.trace.clone(),
                refusals: context.engine().refusals(),
            },
            None,
            RelayTls {
                authority: None,
                exceptions: CertificateExceptions::default(),
                trust: Trust::default_roots(),
                client_certificates: ClientCertificates::default(),
                application_settings: Arc::new(BTreeMap::new()),
            },
            None,
        )
        .await
        .unwrap();

        let endpoint = relay.endpoint();
        let proxy_addr = endpoint.address;
        let auth = format!(
            "Basic {}",
            BASE64.encode(format!("{}:{}", endpoint.username, endpoint.password).as_bytes())
        );

        let send_via_relay = |path: String, auth: String| async move {
            let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!(
                "GET http://127.0.0.1:{}{path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: {auth}\r\nConnection: close\r\n\r\n",
                addr.port(),
                addr.port(),
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out).await;
            out
        };

        // Drive bare-CR cookie request concurrently with a waiting follow-up `/control`
        // request on the same relay, then drive bare-CR redirect + `/control`.
        let mark1 = relay.mark();
        let (hostile_cookie_bytes, waiting_control_bytes) = tokio::join!(
            send_via_relay("/bare-cr-cookie".to_owned(), auth.clone()),
            send_via_relay("/control".to_owned(), auth.clone()),
        );
        assert!(
            hostile_cookie_bytes.is_empty(),
            "zero bytes may reach browser on bare-CR cookie head: {:?}",
            String::from_utf8_lossy(&hostile_cookie_bytes)
        );
        let refusal1 = relay
            .take_refusal(
                &format!("http://127.0.0.1:{}/bare-cr-cookie", addr.port()),
                Some(mark1),
            )
            .expect("relay must record Refusal::InvalidResponse for bare-CR cookie")
            .error();
        assert_eq!(refusal1.code(), NAVIGATION_FAILED.name);
        assert_eq!(
            refusal1.details().unwrap()["error"],
            json!("net::ERR_INVALID_HTTP_RESPONSE")
        );
        assert!(
            String::from_utf8_lossy(&waiting_control_bytes).ends_with("control"),
            "waiting follow-up control request must succeed cleanly"
        );

        let mark2 = relay.mark();
        let hostile_redirect_bytes =
            send_via_relay("/bare-cr-redirect".to_owned(), auth.clone()).await;
        assert_eq!(hostile_redirect_bytes, b"");
        let refusal2 = relay
            .take_refusal(
                &format!("http://127.0.0.1:{}/bare-cr-redirect", addr.port()),
                Some(mark2),
            )
            .expect("relay must record Refusal::InvalidResponse for bare-CR redirect")
            .error();
        assert_eq!(refusal2.code(), NAVIGATION_FAILED.name);
        assert_eq!(
            refusal2.details().unwrap()["error"],
            json!("net::ERR_INVALID_HTTP_RESPONSE")
        );
        let final_control = send_via_relay("/control".to_owned(), auth).await;
        assert!(String::from_utf8_lossy(&final_control).ends_with("control"));
        assert_eq!(redirect_hits.load(Ordering::SeqCst), 0);
        assert!(seen_cookies.lock().is_empty());

        // Drive Navigating::go over a played CDP page: bare-CR failure surfaces
        // navigation_failed (net::ERR_INVALID_HTTP_RESPONSE) with zero committed
        // document.
        let ((connection, conn_driver), mut played) = replay::connected();
        let driver = PageDriver::played(connection);
        let reading = driver.reading(None);
        let nav_driver = driver.clone();
        let (nav_err, (), ()) = tokio::join!(
            async move {
                let result = Navigating {
                    page: nav_driver,
                    wait_until: WaitUntil::Commit,
                    deadline: None,
                }
                .go(To::Url("http://127.0.0.1/bare-cr-cookie".to_owned()))
                .await;
                drop(driver);
                result
            },
            async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Page.navigate");
                played
                    .send(&[replay::answer(
                        &cmd,
                        json!({
                            "frameId": replay::FRAME,
                            "errorText": "net::ERR_INVALID_HTTP_RESPONSE"
                        }),
                    )])
                    .await;
                played.hold().await;
            },
            async {
                let _ = tokio::join!(conn_driver.run(), reading);
            },
        );
        let Err(nav_err) = nav_err else {
            panic!("bare-CR navigation must fail without committing");
        };
        assert_eq!(nav_err.code(), NAVIGATION_FAILED.name);
        assert_eq!(
            nav_err
                .details()
                .and_then(|d| d.get("error"))
                .and_then(Value::as_str),
            Some("net::ERR_INVALID_HTTP_RESPONSE")
        );

        drop(relay);
        session_owner.stop().await;
        origin_server.await.unwrap();
        Ok(json!({ "ok": true }))
    }

    /// End-to-end bare-CR boundary check across the live `EgressRelay` (with a
    /// concurrent waiting follow-up request on the relay) and
    /// `page_navigation::Navigating` (ADRs 0067 and 0118, #4911).
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "in-memory engine test runs on paused Clock and seeded Entropy"
    )]
    fn bare_cr_refusal_blocks_session_side_effects_with_waiting_followup_and_surfaces_navigation_failed()
     {
        let env = TestEnv::new();
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(
                Contribution::new("test").with_handler(Handler::new(&BARE_CR_OP, run_bare_cr_op)),
            );
        let engine = Engine::new(identity, &composition).unwrap();
        runtime().block_on(async {
            let dependencies = Dependencies {
                environment: BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_owned()),
                clock: Clock::paused(env.start_time()),
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };
            let (network, dialer) = transport::in_memory();
            let client = async {
                let (reader, mut writer) = dialer.connect().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let mut reply = async |id: i64, method: &str, params: Value| {
                    let mut line = serde_json::to_vec(
                        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                    )
                    .unwrap();
                    line.push(b'\n');
                    writer.write_all(&line).await.unwrap();
                    loop {
                        let line = lines.next_line().await.unwrap().unwrap();
                        let message: Value = serde_json::from_str(&line).unwrap();
                        if message["id"] == json!(id) {
                            return message;
                        }
                    }
                };
                let _ = reply(
                    0,
                    "hello",
                    json!({
                        "protocol_version": "0.1",
                        "surface": "rust",
                        "needs": "collie",
                        "product_version": "1.4.0",
                    }),
                )
                .await;
                let started = reply(
                    1,
                    "run.start",
                    json!({
                        "run_id": "nav-bare-cr",
                        "settings": { "egress": { "private_ranges": ["127.0.0.0/8"] } },
                    }),
                )
                .await;
                assert!(started.get("result").is_some(), "{started}");
                let checked =
                    reply(2, "test.nav_bare_cr", json!({ "run_id": "nav-bare-cr" })).await;
                assert_eq!(checked["result"], json!({ "ok": true }), "{checked}");
                let _ = reply(3, "run.finish", json!({ "run_id": "nav-bare-cr" })).await;
                drop(reply);
                writer.shutdown().await.unwrap();
            };
            let (served, ()) = tokio::join!(
                engine.run_attached(EngineNetwork::InMemory(network), dependencies),
                client
            );
            served.unwrap();
        });
    }
}
