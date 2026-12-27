//! The cached transport through the driver's fetch, over a scripted site
//! that records each request it receives, a real Response cache in the
//! test's folder and the test Clock on Tokio's paused clock: a fresh
//! response is served with no request, a stale one is revalidated and a
//! 304 serves its stored body, a `Vary: Cookie` response is keyed on the
//! cookie, a pool Session's logged-in page is its own until it retires,
//! and a cut body is never stored.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Tokio's paused clock (ADR 0059)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "the scripted site's answers and requests are each read or written in one step, never across an `.await`"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::response_cache::{Caching, ResponseCache, ResponseSource};
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::response_cache::CacheMode;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
use goodfetch_test_support::TestEnv;
use url::Url;

use super::over;
use crate::driver::{
    Body, FetchBounds, Fetched, Hop, Reuse, Sending, Sent, Transport, TransportFailure, fetch,
};

/// One answer of the scripted site: its status, its headers and its body,
/// cut after its bytes when `cut`.
struct Answer {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: &'static [u8],
    cut: bool,
}

/// A site answering its scripted answers in order, one per request, and
/// recording each request's headers.
#[derive(Default)]
struct Site {
    answers: Mutex<VecDeque<Answer>>,
    received: Mutex<Vec<crate::headers::Headers>>,
}

impl Site {
    fn answering(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            received: Mutex::default(),
        })
    }

    fn received(&self) -> Vec<crate::headers::Headers> {
        self.received.lock().unwrap().clone()
    }
}

/// A body of one chunk, then its end or a cut.
struct Chunks(VecDeque<Result<Option<Bytes>, TransportFailure>>);

impl Body for Chunks {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let next = self.0.pop_front().unwrap_or(Ok(None));
        Box::pin(async move { next })
    }
}

impl Transport for Site {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        self.received.lock().unwrap().push(hop.headers.clone());
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("the site was sent no more request than it answers");
        Box::pin(async move {
            let end = if answer.cut {
                Err(TransportFailure::ConnectionClosed)
            } else {
                Ok(None)
            };
            Ok(Sent {
                status: answer.status,
                headers: answer
                    .headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                body: Box::new(Chunks(
                    [Ok(Some(Bytes::from_static(answer.body))), end].into(),
                )),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }
}

fn ok(headers: Vec<(&'static str, &'static str)>, body: &'static [u8]) -> Answer {
    Answer {
        status: 200,
        headers,
        body,
        cut: false,
    }
}

/// A page fresh for a minute, with validators to revalidate it by.
fn minute(body: &'static [u8]) -> Answer {
    ok(
        vec![
            ("content-type", "text/html"),
            ("cache-control", "max-age=60"),
            ("etag", "\"v1\""),
            ("last-modified", "Mon, 05 Jan 2026 08:00:00 GMT"),
        ],
        body,
    )
}

/// The test's clock, its cache under `revalidate` and the cached
/// transport over `site`.
struct Fetching {
    clock: Clock,
    caching: Arc<Caching>,
    site: Arc<dyn Transport>,
    transport: Arc<dyn Transport>,
    _env: TestEnv,
}

impl Fetching {
    fn over(site: &Arc<Site>) -> Self {
        let env = TestEnv::new();
        let cache = ResponseCache::of(
            env.home().join("0.1").join("response-cache"),
            None,
            Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
            CountedWork::default(),
        );
        let clock = Clock::paused(
            goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
        );
        let caching = Caching::of(
            ResponseSource::of(&cache, CacheMode::Revalidate),
            "ada",
            RunId::parse("run").unwrap(),
            clock,
        )
        .expect("the cache is on");
        let site = Arc::clone(site) as Arc<dyn Transport>;
        Self {
            clock,
            transport: over(&caching, Arc::clone(&site)),
            caching,
            site,
            _env: env,
        }
    }

    /// The cached transport of the Run's pool Session `session`.
    fn of_session(&self, session: &SessionId) -> Arc<dyn Transport> {
        over(&self.caching.of_session(session), Arc::clone(&self.site))
    }

    async fn fetch(&self, hop: &Hop) -> Result<Fetched, &'static str> {
        self.fetch_on(&self.transport, hop).await
    }

    async fn fetch_on(
        &self,
        transport: &Arc<dyn Transport>,
        hop: &Hop,
    ) -> Result<Fetched, &'static str> {
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        fetch(transport.as_ref(), hop, &bounds, &self.clock)
            .await
            .map_err(|failure| failure.error().code())
    }
}

fn page() -> Hop {
    Hop::get(Url::parse("https://cache.test/page").unwrap())
}

fn header<'a>(headers: &'a crate::headers::Headers, name: &str) -> Option<&'a str> {
    headers.get(name)
}

/// A fresh response is served with no request: the site receives the
/// first request alone, and the second fetch gets its body.
/// Covers: `story:6-37`, `setting:cache.mode`
#[tokio::test(start_paused = true)]
async fn a_fresh_response_is_served_with_no_request() {
    let site = Site::answering(vec![minute(b"<p>first</p>")]);
    let fetching = Fetching::over(&site);

    let first = fetching.fetch(&page()).await.unwrap();
    tokio::time::advance(Duration::from_secs(30)).await;
    let second = fetching.fetch(&page()).await.unwrap();

    assert_eq!(site.received().len(), 1);
    assert_eq!(
        (second.status, &second.body[..]),
        (200, &b"<p>first</p>"[..])
    );
    assert_eq!(first.body, second.body);
    assert_eq!(header(&second.headers, "age"), Some("30"));
}

/// A stale response is revalidated with `If-None-Match` and
/// `If-Modified-Since`, and the site's 304 serves the stored body.
/// Covers: `story:6-37`
#[tokio::test(start_paused = true)]
async fn a_stale_response_is_revalidated_and_a_304_serves_its_stored_body() {
    let site = Site::answering(vec![
        minute(b"<p>stored</p>"),
        Answer {
            status: 304,
            headers: vec![("etag", "\"v1\""), ("cache-control", "max-age=60")],
            body: b"",
            cut: false,
        },
    ]);
    let fetching = Fetching::over(&site);

    fetching.fetch(&page()).await.unwrap();
    tokio::time::advance(Duration::from_secs(120)).await;
    let revalidated = fetching.fetch(&page()).await.unwrap();

    let received = site.received();
    assert_eq!(received.len(), 2);
    assert_eq!(
        (
            header(&received[1], "if-none-match"),
            header(&received[1], "if-modified-since")
        ),
        (Some("\"v1\""), Some("Mon, 05 Jan 2026 08:00:00 GMT"))
    );
    assert_eq!(header(&received[0], "if-none-match"), None);
    assert_eq!(
        (revalidated.status, &revalidated.body[..]),
        (200, &b"<p>stored</p>"[..])
    );
}

/// A `Vary: Cookie` response is keyed on the cookie: a request carrying a
/// cookie is sent to the site, never answered with the response stored
/// for the request with none, which is served again to a request with none.
/// Covers: `story:6-37`
#[tokio::test(start_paused = true)]
async fn a_response_varying_on_cookie_is_keyed_on_it() {
    let varying = |body| {
        ok(
            vec![
                ("content-type", "text/html"),
                ("cache-control", "max-age=60"),
                ("vary", "Cookie"),
            ],
            body,
        )
    };
    let site = Site::answering(vec![varying(b"<p>anyone</p>"), varying(b"<p>ada</p>")]);
    let fetching = Fetching::over(&site);
    let with_cookie = Hop {
        headers: [("cookie", "session=ada")].into_iter().collect(),
        ..page()
    };

    fetching.fetch(&page()).await.unwrap();
    let ada = fetching.fetch(&with_cookie).await.unwrap();
    let anyone = fetching.fetch(&page()).await.unwrap();

    assert_eq!(site.received().len(), 2);
    assert_eq!(&ada.body[..], b"<p>ada</p>");
    assert_eq!(&anyone.body[..], b"<p>anyone</p>");
}

/// A page a pool Session fetched with its cookie is served to it again
/// with no request, never to another Session of the Run nor to the Run's
/// own transport, and no longer to it once it retired.
/// Covers: `story:6-39`
#[tokio::test(start_paused = true)]
async fn a_sessions_logged_in_page_is_its_own_until_it_retires() {
    let site = Site::answering(vec![
        minute(b"<p>ada</p>"),
        minute(b"<p>bob</p>"),
        minute(b"<p>run</p>"),
        minute(b"<p>ada again</p>"),
    ]);
    let fetching = Fetching::over(&site);
    let (first, second) = (SessionId("s1".to_owned()), SessionId("s2".to_owned()));
    let (ada, bob) = (fetching.of_session(&first), fetching.of_session(&second));
    let logged_in = |who: &str| Hop {
        headers: [("cookie", format!("session={who}"))].into_iter().collect(),
        ..page()
    };

    let mut bodies = Vec::new();
    for (transport, who) in [(&ada, "ada"), (&ada, "ada"), (&bob, "bob")] {
        bodies.push(
            fetching
                .fetch_on(transport, &logged_in(who))
                .await
                .unwrap()
                .body,
        );
    }
    bodies.push(fetching.fetch(&logged_in("ada")).await.unwrap().body);
    fetching.caching.forget(&first).await;
    bodies.push(
        fetching
            .fetch_on(&ada, &logged_in("ada"))
            .await
            .unwrap()
            .body,
    );

    assert_eq!(site.received().len(), 4);
    assert_eq!(
        bodies.iter().map(|body| &body[..]).collect::<Vec<_>>(),
        [
            &b"<p>ada</p>"[..],
            b"<p>ada</p>",
            b"<p>bob</p>",
            b"<p>run</p>",
            b"<p>ada again</p>"
        ]
    );
}

/// A body cut before its end is never stored: the next fetch of the page
/// goes to the site.
/// Covers: `story:6-37`, `story:5-126`
#[tokio::test(start_paused = true)]
async fn a_cut_body_is_not_stored() {
    let site = Site::answering(vec![
        Answer {
            cut: true,
            ..minute(b"<p>cut")
        },
        minute(b"<p>whole</p>"),
    ]);
    let fetching = Fetching::over(&site);

    let cut = fetching.fetch(&page()).await;
    let whole = fetching.fetch(&page()).await.unwrap();

    assert!(cut.is_err());
    assert_eq!(site.received().len(), 2);
    assert_eq!(&whole.body[..], b"<p>whole</p>");
}

/// A compressed body whose transfer ended whole while its gzip stream broke
/// off early fails with `response_truncated` and is never stored in the
/// Response cache: the next fetch reaches the site (ADR 0118; pitfall H15).
/// Covers: `story:5-126`
#[tokio::test(start_paused = true)]
async fn a_cut_compressed_body_in_a_whole_transfer_is_not_stored() {
    // Valid gzip header followed by the first bytes of a deflate stream,
    // truncated before the end-of-block and trailer (like `/cut/gzip`).
    const CUT_GZIP: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xb3, 0x29, 0xb0, 0xca,
    ];
    let site = Site::answering(vec![
        ok(
            vec![
                ("content-type", "text/html"),
                ("content-encoding", "gzip"),
                ("cache-control", "max-age=60"),
                ("etag", "\"v1\""),
            ],
            CUT_GZIP,
        ),
        minute(b"<p>whole</p>"),
    ]);
    let fetching = Fetching::over(&site);

    let cut = fetching.fetch(&page()).await.unwrap_err();
    let whole = fetching.fetch(&page()).await.unwrap();

    assert_eq!(cut, "response_truncated");
    assert_eq!(site.received().len(), 2);
    assert_eq!(&whole.body[..], b"<p>whole</p>");
}

/// A Run whose source only sends, `cache.mode: off`, gets no cached
/// transport: its hops leave on its own transport alone.
/// Covers: `story:6-38`, `setting:cache.mode`
#[tokio::test(start_paused = true)]
async fn a_run_with_the_cache_off_gets_no_cached_transport() {
    let caching = Caching::of(
        ResponseSource::default(),
        "ada",
        RunId::parse("run").unwrap(),
        Clock::paused(std::time::UNIX_EPOCH),
    );

    assert!(caching.is_none());
}

/// The HTTP tier answers from a WARC recording without calling its
/// underlying transport, refuses a missing request with
/// `response_not_recorded` (not retryable), and fails a truncated recorded
/// response with `response_truncated` (ADR 0105).
///
const REPLAY_WARC: &str = concat!(
    "WARC/1.1\r\n",
    "WARC-Type: warcinfo\r\n",
    "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000001>\r\n",
    "WARC-Date: 2026-01-05T09:00:00Z\r\n",
    "Content-Type: application/warc-fields\r\n",
    "Content-Length: 23\r\n\r\n",
    "software: goodfetch/0.1\r\n\r\n",
    "WARC/1.1\r\n",
    "WARC-Type: response\r\n",
    "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000002>\r\n",
    "WARC-Date: 2026-01-05T09:00:01Z\r\n",
    "WARC-Target-URI: https://cache.test/page\r\n",
    "Content-Type: application/http; msgtype=response\r\n",
    "Content-Length: 55\r\n\r\n",
    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>warc</p>\r\n\r\n",
    "WARC/1.1\r\n",
    "WARC-Type: response\r\n",
    "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000003>\r\n",
    "WARC-Date: 2026-01-05T09:00:02Z\r\n",
    "WARC-Target-URI: https://cache.test/cut\r\n",
    "WARC-Truncated: disconnect\r\n",
    "Content-Type: application/http; msgtype=response\r\n",
    "Content-Length: 50\r\n\r\n",
    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>cut\r\n\r\n",
);

/// Covers: `story:6-52`, `story:6-53`
#[tokio::test(start_paused = true)]
async fn a_replaying_http_tier_answers_recorded_fails_missing_and_truncates_cut() {
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_recording::Recordings;
    use goodfetch_protocol::response_limits::DEFAULT_MAX_DECOMPRESSION_RATIO;

    let env = TestEnv::new();
    let warc_file = env.folder().join("site.warc");
    std::fs::write(&warc_file, REPLAY_WARC.as_bytes()).unwrap();
    let warc_path = warc_file.to_string_lossy().into_owned();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let recordings = Recordings::default();
    let replayed = recordings
        .open_replay(
            &warc_path,
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &owner,
        )
        .await
        .unwrap();
    let run_id = RunId::parse("replay-http").unwrap();
    recordings.attach(run_id.clone(), replayed);

    let site = Site::answering(vec![minute(b"<p>live</p>")]);
    let caching = Caching::of(
        ResponseSource::default().recording(recordings.get(&run_id).unwrap()),
        "ada",
        run_id.clone(),
        Clock::paused(std::time::UNIX_EPOCH),
    )
    .unwrap();
    let transport = super::over(&caching, Arc::clone(&site) as Arc<dyn Transport>);
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };
    let clock = Clock::paused(std::time::UNIX_EPOCH);

    let hit = crate::driver::fetch(
        transport.as_ref(),
        &Hop::get("https://cache.test/page".parse().unwrap()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(&hit.body[..], b"<p>warc</p>");
    assert!(matches!(
        hit.origin,
        Some(goodfetch_protocol::foxhound::provenance::ResponseOrigin::ResponseRecording { .. })
    ));

    let missing = crate::driver::fetch(
        transport.as_ref(),
        &Hop::get("https://cache.test/page?extra=1".parse().unwrap()),
        &bounds,
        &clock,
    )
    .await
    .unwrap_err();
    assert_eq!(missing.error().code(), "response_not_recorded");
    assert!(!missing.error().retryable());
    assert_eq!(
        missing.error().details().unwrap()["nearest"],
        serde_json::json!(["https://cache.test/page"])
    );

    let truncated = crate::driver::fetch(
        transport.as_ref(),
        &Hop::get("https://cache.test/cut".parse().unwrap()),
        &bounds,
        &clock,
    )
    .await
    .unwrap_err();
    assert_eq!(truncated.error().code(), "response_truncated");

    // The underlying live transport saw zero requests.
    assert_eq!(site.received(), [] as [crate::headers::Headers; 0]);

    let report = recordings.take_report_of(&run_id).unwrap();
    assert_eq!(report.mode, "replay");
    assert_eq!(report.responses_used, 2);
    assert_eq!(report.misses, vec!["GET https://cache.test/page?extra=1"]);
}

#[derive(Debug, Default)]
struct CapturedList(Mutex<Vec<(String, bool, Bytes)>>);

impl goodfetch_engine::response_cache::Capture for CapturedList {
    fn capture(
        &self,
        request: goodfetch_engine::response_cache::CacheRequest,
        _head: goodfetch_engine::response_cache::ResponseHead,
        body: Bytes,
        truncated: bool,
        _now: std::time::SystemTime,
    ) -> goodfetch_engine::response_cache::Capturing<'_> {
        let mut guard = self.0.lock().unwrap();
        guard.push((request.url, truncated, body));
        let seq = guard.len() as u64;
        Box::pin(async move { seq })
    }

    fn mark_truncated(&self, _sequence: u64) {}
}

fn recording_test_answers() -> Vec<Answer> {
    vec![
        Answer {
            status: 200,
            headers: vec![("content-type", "text/plain")],
            body: b"live-0",
            cut: false,
        },
        Answer {
            status: 200,
            headers: vec![("content-type", "text/plain")],
            body: b"live-1",
            cut: false,
        },
        Answer {
            status: 200,
            headers: vec![("content-length", "40")],
            body: b"half",
            cut: true,
        },
    ]
}

/// An HTTP tier in `mode: "record"` records both whole and cut responses,
/// reads no cache entry while still storing into the cache (ADR 0105, #800).
/// Covers: `story:6-55`, `story:6-57`
#[tokio::test]
async fn a_recording_http_tier_captures_whole_and_cut_responses_and_bypasses_cache_read() {
    use goodfetch_engine::response_cache::Capture;

    let env = TestEnv::new();
    let cache = ResponseCache::of(
        env.home().join("0.1").join("response-cache"),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    );
    let clock = Clock::paused(
        goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
    );
    let captured = Arc::new(CapturedList::default());
    let source = ResponseSource::of(&cache, CacheMode::Replay)
        .capturing(Arc::clone(&captured) as Arc<dyn Capture>);
    let caching = Caching::of(source, "ada", RunId::parse("record-http").unwrap(), clock).unwrap();

    let site = Site::answering(recording_test_answers());
    let transport = over(&caching, Arc::clone(&site) as Arc<dyn Transport>);
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };

    let live_url: url::Url = "https://cache.test/live".parse().unwrap();
    let first = fetch(
        transport.as_ref(),
        &Hop::get(live_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(first.body.as_ref(), b"live-0");

    // Second fetch in record mode bypasses the cache read and fetches live-1.
    let second = fetch(
        transport.as_ref(),
        &Hop::get(live_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(second.body.as_ref(), b"live-1");

    // Cut response fails with response_truncated AND is recorded as truncated.
    let cut_err = fetch(
        transport.as_ref(),
        &Hop::get("https://cache.test/cut".parse().unwrap()),
        &bounds,
        &clock,
    )
    .await
    .unwrap_err();
    assert_eq!(cut_err.error().code(), "response_truncated");

    assert_eq!(
        captured.0.lock().unwrap().clone(),
        vec![
            (
                "https://cache.test/live".to_owned(),
                false,
                Bytes::from_static(b"live-0"),
            ),
            (
                "https://cache.test/live".to_owned(),
                false,
                Bytes::from_static(b"live-1"),
            ),
            (
                "https://cache.test/cut".to_owned(),
                true,
                Bytes::from_static(b"half"),
            ),
        ]
    );

    // Meanwhile, a subsequent cache-replay Run serves what the record Run stored.
    let cache_only = Caching::of(
        ResponseSource::of(&cache, CacheMode::Replay),
        "ada",
        RunId::parse("after-record").unwrap(),
        clock,
    )
    .unwrap();
    let cached_transport = over(&cache_only, Arc::clone(&site) as Arc<dyn Transport>);
    let hit = fetch(
        cached_transport.as_ref(),
        &Hop::get(live_url),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(hit.body.as_ref(), b"live-1");
    assert_eq!(site.received().len(), 3);
}

/// A response fetched under `tls.trusted_cas`, `tls.client_certificates` or
/// `tls.accept_invalid_certs` (`custom_tls == true`) is never stored in the
/// Response cache, and a deferred store discarded after a Block cause or
/// failed Page check never enters the cache while a committed one is served
/// (ADRs 0006, 0046; issue 795).
/// Covers: `story:6-40`
#[tokio::test]
async fn custom_tls_and_discarded_deferred_stores_never_enter_the_cache() {
    use super::{DeferredStores, for_chain};

    struct CustomTlsSite(Arc<Site>);

    impl Transport for CustomTlsSite {
        fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
            Box::pin(async move {
                let mut sent = self.0.send(hop, reuse).await?;
                sent.custom_tls = true;
                Ok(sent)
            })
        }
    }

    let env = TestEnv::new();
    let cache = ResponseCache::of(
        env.home().join("0.1").join("response-cache"),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    );
    let clock = Clock::paused(
        goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
    );
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };
    let caching = Caching::of(
        ResponseSource::of(&cache, CacheMode::Replay),
        "ada",
        RunId::parse("http-custom-tls").unwrap(),
        clock,
    )
    .unwrap();

    // Custom TLS (trusted_cas / client_certificates / accept_invalid_certs): never stored.
    let tls_site = Site::answering(vec![minute(b"tls-1"), minute(b"tls-2")]);
    let tls_transport = over(
        &caching,
        Arc::new(CustomTlsSite(Arc::clone(&tls_site))) as Arc<dyn Transport>,
    );
    let tls_url = Url::parse("https://cache.test/custom-tls").unwrap();
    let first = fetch(
        tls_transport.as_ref(),
        &Hop::get(tls_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    let second = fetch(tls_transport.as_ref(), &Hop::get(tls_url), &bounds, &clock)
        .await
        .unwrap();
    assert_eq!(
        (first.body.as_ref(), second.body.as_ref()),
        (b"tls-1".as_slice(), b"tls-2".as_slice())
    );
    assert_eq!(tls_site.received().len(), 2);

    // Deferred store marked kept_out (e.g., Block cause or failed Page check): never stored.
    let deferred_site = Site::answering(vec![minute(b"bad-page"), minute(b"good-page")]);
    let kept_out_deferred = DeferredStores::default();
    let deferred_transport = for_chain(
        &caching,
        Arc::clone(&deferred_site) as Arc<dyn Transport>,
        Some(kept_out_deferred.clone()),
        false,
    );
    let deferred_url = Url::parse("https://cache.test/deferred-check").unwrap();
    let first = fetch(
        deferred_transport.as_ref(),
        &Hop::get(deferred_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(first.body.as_ref(), b"bad-page");
    kept_out_deferred.keep_out();
    kept_out_deferred.commit().await;

    // Next fetch reaches the site and, once committed, is served from cache.
    let ok_deferred = DeferredStores::default();
    let ok_transport = for_chain(
        &caching,
        Arc::clone(&deferred_site) as Arc<dyn Transport>,
        Some(ok_deferred.clone()),
        false,
    );
    let second = fetch(
        ok_transport.as_ref(),
        &Hop::get(deferred_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(second.body.as_ref(), b"good-page");
    ok_deferred.commit().await;

    let third = fetch(
        ok_transport.as_ref(),
        &Hop::get(deferred_url),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(third.body.as_ref(), b"good-page");
    assert_eq!(deferred_site.received().len(), 2);
}

/// On the HTTP tier, a request carrying a resolved secret in its headers is
/// never stored in the Response cache (ADRs 0016 and 0046; issue 795).
/// Covers: `story:6-40`
#[tokio::test]
async fn an_http_request_carrying_a_resolved_secret_is_never_stored() {
    use goodfetch_engine::mask::{Masks, Reach, Redaction};
    use secrecy::SecretString;

    let env = TestEnv::new();
    let cache = ResponseCache::of(
        env.home().join("0.1").join("response-cache"),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    );
    let clock = Clock::paused(
        goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
    );
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };
    let masks = Masks::default();
    let mask = masks.for_run(Redaction::On);
    let secret = "gf-secret-token-for-http-tier-test";
    mask.join(
        "api_key",
        &SecretString::from(secret.to_owned()),
        Reach::Value,
    );

    let caching = Caching::of(
        ResponseSource::of(&cache, CacheMode::Replay),
        "ada",
        RunId::parse("http-secret").unwrap(),
        clock,
    )
    .unwrap()
    .with_masks(masks);

    let site = Site::answering(vec![minute(b"s1"), minute(b"s2")]);
    let transport = over(&caching, Arc::clone(&site) as Arc<dyn Transport>);
    let mut hop = Hop::get(Url::parse("https://cache.test/secret-api").unwrap());
    hop.headers.push("x-api-key", secret);

    let first = fetch(transport.as_ref(), &hop, &bounds, &clock)
        .await
        .unwrap();
    let second = fetch(transport.as_ref(), &hop, &bounds, &clock)
        .await
        .unwrap();
    assert_eq!(
        (first.body.as_ref(), second.body.as_ref()),
        (b"s1".as_slice(), b"s2".as_slice())
    );
    assert_eq!(site.received().len(), 2);
    drop(mask);
}

/// Incomplete gzip, missing final chunk, and short `Content-Length` all fail
/// with `response_truncated`, record `truncated = true`, and leave zero
/// Response cache entries, while valid empty bodies and close-delimited
/// responses succeed and cache normally (#4912).
#[tokio::test]
async fn cut_variants_never_cache_while_empty_and_close_delimited_complete() {
    use goodfetch_engine::response_cache::Capture;

    /// Gzip header + truncated deflate block (5 bytes declared, 2 present).
    const CUT_GZIP: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x05, 0x00, 0xfa, 0xff,
        b'h', b'e',
    ];

    let env = TestEnv::new();
    let cache = ResponseCache::of(
        env.home().join("0.1").join("response-cache"),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    );
    let clock = Clock::paused(
        goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
    );
    let captured = Arc::new(CapturedList::default());
    let source = ResponseSource::of(&cache, CacheMode::Replay)
        .capturing(Arc::clone(&captured) as Arc<dyn Capture>);
    let caching = Caching::of(source, "ada", RunId::parse("cut-variants").unwrap(), clock).unwrap();

    let site = Site::answering(vec![
        // 1. Incomplete gzip (reaches chunk EOF, fails during decoding::finish)
        Answer {
            status: 200,
            headers: vec![
                ("content-type", "text/html"),
                ("content-encoding", "gzip"),
                ("cache-control", "max-age=60"),
            ],
            body: CUT_GZIP,
            cut: false,
        },
        // 2. Missing final chunk (chunked framing broken mid-stream)
        Answer {
            status: 200,
            headers: vec![
                ("content-type", "text/html"),
                ("transfer-encoding", "chunked"),
                ("cache-control", "max-age=60"),
            ],
            body: b"<p>chunk",
            cut: true,
        },
        // 3. Short Content-Length (cut after partial bytes)
        Answer {
            status: 200,
            headers: vec![
                ("content-type", "text/html"),
                ("content-length", "200"),
                ("cache-control", "max-age=60"),
            ],
            body: b"<p>short",
            cut: true,
        },
        // 4. Valid empty body with Content-Length: 0
        Answer {
            status: 200,
            headers: vec![
                ("content-type", "text/plain"),
                ("content-length", "0"),
                ("cache-control", "max-age=60"),
            ],
            body: b"",
            cut: false,
        },
        // 5. Close-delimited response (no Content-Length, no Transfer-Encoding)
        Answer {
            status: 200,
            headers: vec![
                ("content-type", "text/plain"),
                ("cache-control", "max-age=60"),
            ],
            body: b"close-delimited-ok",
            cut: false,
        },
    ]);
    let transport = over(&caching, Arc::clone(&site) as Arc<dyn Transport>);
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };

    let gzip_url: Url = "https://cache.test/cut-gzip".parse().unwrap();
    let chunk_url: Url = "https://cache.test/cut-chunk".parse().unwrap();
    let short_url: Url = "https://cache.test/cut-short".parse().unwrap();
    let empty_url: Url = "https://cache.test/empty".parse().unwrap();
    let close_url: Url = "https://cache.test/close".parse().unwrap();

    let assert_cut = |url: &Url, expected_len: Option<u64>| {
        let transport = Arc::clone(&transport);
        let url = url.clone();
        let bounds_ref = &bounds;
        async move {
            let err = fetch(transport.as_ref(), &Hop::get(url), bounds_ref, &clock)
                .await
                .unwrap_err();
            assert_eq!(err.error().code(), "response_truncated");
            assert_eq!(
                err.error()
                    .details()
                    .and_then(|details| details.get("expected"))
                    .and_then(serde_json::Value::as_u64),
                expected_len
            );
        }
    };
    assert_cut(&gzip_url, None).await;
    assert_cut(&chunk_url, None).await;
    assert_cut(&short_url, Some(200)).await;

    let empty = fetch(
        transport.as_ref(),
        &Hop::get(empty_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert!(empty.body.is_empty());

    let close = fetch(
        transport.as_ref(),
        &Hop::get(close_url.clone()),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(close.body.as_ref(), b"close-delimited-ok");

    assert_eq!(
        captured.0.lock().unwrap().clone(),
        vec![
            (gzip_url.to_string(), true, Bytes::from_static(CUT_GZIP)),
            (chunk_url.to_string(), true, Bytes::from_static(b"<p>chunk")),
            (short_url.to_string(), true, Bytes::from_static(b"<p>short")),
            (empty_url.to_string(), false, Bytes::new()),
            (
                close_url.to_string(),
                false,
                Bytes::from_static(b"close-delimited-ok"),
            ),
        ]
    );

    // Verify a cache-replay Run hits empty & close-delimited from cache,
    // while none of the three cut URLs entered the Response cache.
    let cache_only = Caching::of(
        ResponseSource::of(&cache, CacheMode::Replay),
        "ada",
        RunId::parse("after-cuts").unwrap(),
        clock,
    )
    .unwrap();
    let replay_site = Site::answering(vec![
        minute(b"fresh-gzip"),
        minute(b"fresh-chunk"),
        minute(b"fresh-short"),
    ]);
    let replay_transport = over(&cache_only, Arc::clone(&replay_site) as Arc<dyn Transport>);
    assert!(
        fetch(
            replay_transport.as_ref(),
            &Hop::get(empty_url),
            &bounds,
            &clock
        )
        .await
        .unwrap()
        .body
        .is_empty()
    );
    assert_eq!(
        fetch(
            replay_transport.as_ref(),
            &Hop::get(close_url),
            &bounds,
            &clock
        )
        .await
        .unwrap()
        .body
        .as_ref(),
        b"close-delimited-ok"
    );
    assert_eq!(
        replay_site.received().len(),
        0,
        "valid empty and close-delimited bodies must serve from cache"
    );

    fetch(
        replay_transport.as_ref(),
        &Hop::get(gzip_url),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    fetch(
        replay_transport.as_ref(),
        &Hop::get(chunk_url),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    fetch(
        replay_transport.as_ref(),
        &Hop::get(short_url),
        &bounds,
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(
        replay_site.received().len(),
        3,
        "none of the cut responses may enter the Response cache"
    );
}

/// `Teed` forwards `Body::abort()` to its inner body so unaccepted or
/// abandoned bodies stop cleanly (#4912).
#[tokio::test]
async fn teed_forwards_abort_to_inner_body() {
    use std::sync::atomic::Ordering;

    use crate::sync::AtomicBool;

    struct AbortBody(Arc<AtomicBool>);

    impl Body for AbortBody {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            Box::pin(async { Ok(None) })
        }

        fn abort(&mut self) -> crate::driver::Finishing<'_> {
            let aborted = Arc::clone(&self.0);
            Box::pin(async move {
                aborted.store(true, Ordering::SeqCst);
            })
        }
    }

    struct AbortTransport(Arc<AtomicBool>);

    impl Transport for AbortTransport {
        fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let aborted = Arc::clone(&self.0);
            Box::pin(async move {
                Ok(Sent {
                    status: 200,
                    headers: vec![
                        ("content-type".to_owned(), "application/pdf".to_owned()),
                        ("cache-control".to_owned(), "max-age=60".to_owned()),
                    ]
                    .into_iter()
                    .collect(),
                    body: Box::new(AbortBody(aborted)),
                    reused: false,
                    decoded: false,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }
    }

    let env = TestEnv::new();
    let cache = ResponseCache::of(
        env.home().join("0.1").join("response-cache"),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    );
    let clock = Clock::paused(
        goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
    );
    let caching = Caching::of(
        ResponseSource::of(&cache, CacheMode::Revalidate),
        "ada",
        RunId::parse("teed-abort").unwrap(),
        clock,
    )
    .unwrap();
    let aborted = Arc::new(AtomicBool::new(false));
    let transport = over(
        &caching,
        Arc::new(AbortTransport(Arc::clone(&aborted))) as Arc<dyn Transport>,
    );
    let mut sent = transport.send(&page(), Reuse::Allowed).await.unwrap();
    sent.body.abort().await;
    assert!(
        aborted.load(Ordering::SeqCst),
        "Teed must forward Body::abort() to its inner body"
    );
}
