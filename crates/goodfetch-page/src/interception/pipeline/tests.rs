//! Pipeline response-stage staging, single-read reuse, limit enforcement,
//! document-reader staging, and fulfilled-path staging without a real browser
//! (ADRs 0118 and 0119, issue #2919).
use std::sync::Arc;

use crate::sync::{AtomicBool, AtomicU64, AtomicUsize, StaticAtomicU16};

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_engine::CallError;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
use goodfetch_engine::response_cache::{Caching, EntryScope, ResponseHead};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::events::PageEventName;
use goodfetch_protocol::page::route::RouteId;
use goodfetch_test_support::{TestEnv, runtime};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::cached::Storing;
use super::{Held, PageContext, Sender, Stage, Taken};
use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay::{self, Played, answer, event};
use crate::cdp::{CdpPage, InterceptionEvent, PausedRequest};
use crate::interception::answers::{Answer, Answers};
use crate::interception::navigations::PendingNavigation;
use crate::interception::steps::{Blocking, Overrides};
use crate::interception::{
    EngineRequests, Learned, LeftFailure, PageState, RunPowers, SessionInterception, lock,
};
use crate::live_run::{LiveRun, played_page};
use crate::page_events::tests::read_body_handle;
use crate::page_events::{
    Listening, PageEvents, PageEventsOptions, Refusals, StagedBody, WaitDeadline,
};
use crate::page_value::{
    Admission, DocumentJudgment, DocumentReader, DocumentResponse, Navigation, NavigationGate,
    PageValue, Permit, ReadDocument, Reader, Reading, Refusal,
};
use crate::sync::Mutex;

const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

#[derive(Debug)]
struct AlwaysHoldLease;

impl LeaseCheck for AlwaysHoldLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        Ok(())
    }

    fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
        unreachable!("test lease never ends")
    }
}

#[derive(Debug)]
struct BodyReadingGate {
    refuse: Option<Refusal>,
}

impl NavigationGate for BodyReadingGate {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        Box::pin(async { Ok(Permit::unlimited()) })
    }

    fn sending<'a>(&'a self, _url: &'a str) -> crate::page_value::Sending<'a> {
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        let result = match &self.refuse {
            Some(refusal) => Err(refusal.clone()),
            None => Ok(()),
        };
        Box::pin(async move { result })
    }

    fn reads_document_body(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct CountingPermitGate {
    issued: Arc<AtomicUsize>,
    live: Arc<AtomicUsize>,
}

impl CountingPermitGate {
    fn new() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let issued = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        (
            Self {
                issued: Arc::clone(&issued),
                live: Arc::clone(&live),
            },
            issued,
            live,
        )
    }
}

impl NavigationGate for CountingPermitGate {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        self.issued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let live = Arc::clone(&self.live);
        Box::pin(async move {
            Ok(Permit::new(move || {
                live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }))
        })
    }

    fn sending<'a>(&'a self, _url: &'a str) -> crate::page_value::Sending<'a> {
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(async { Ok(()) })
    }

    fn reads_document_body(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct ScriptedReader {
    after_body: Reading,
}

impl DocumentReader for ScriptedReader {
    fn read(&self, _document: &ReadDocument<'_>, body: Option<&[u8]>) -> Reading {
        match body {
            None => Reading::Body,
            Some(_) => self.after_body.clone(),
        }
    }
}

struct Harness {
    live: LiveRun,
    events: PageEvents,
    context: PageContext,
    cdp: CdpPage,
    played: Played,
    loaded: Listening,
}

impl Harness {
    fn deadline(&self) -> WaitDeadline {
        self.events
            .wait_deadline(Some(Some(5_000)))
            .expect("invariant: five seconds is a valid wait")
    }

    async fn paused(
        &mut self,
        request_id: &str,
        network_id: &str,
        frame_id: &str,
        url: &str,
        status: u16,
        headers: &[(&str, &str)],
    ) -> PausedRequest {
        let params = paused_response_params(request_id, network_id, frame_id, url, status, headers);
        let mut stream = self.cdp.paused_events(false);
        assert!(
            self.played
                .send(&[event("Fetch.requestPaused", params)])
                .await
        );
        match stream.next().await {
            Some(InterceptionEvent::Paused(paused)) => paused,
            other => panic!("expected paused event, got {other:?}"),
        }
    }

    async fn finish_and_read_bytes(
        &mut self,
        network_id: &str,
        url: &str,
        headers: &Value,
        encoded_length: f64,
    ) -> Vec<u8> {
        finish_network(
            &mut self.played,
            &mut self.loaded,
            network_id,
            url,
            headers,
            encoded_length,
        )
        .await;
        let handle = self
            .events
            .body(network_id, Form::Catalog, self.deadline())
            .await
            .expect("staged body must be readable");
        read_body_handle(&self.live, &handle).await
    }
}

fn page_context(
    live: &LiveRun,
    driver: &PageDriver,
    events: &PageEvents,
    page_id: watch::Receiver<PageId>,
    caching: Option<Arc<Caching>>,
) -> PageContext {
    page_context_with_favicon(
        live,
        driver,
        events,
        page_id,
        caching,
        false,
        Refusals::default(),
    )
}

fn page_context_with_favicon(
    live: &LiveRun,
    driver: &PageDriver,
    events: &PageEvents,
    page_id: watch::Receiver<PageId>,
    caching: Option<Arc<Caching>>,
    suppress_favicon: bool,
    refusals: Refusals,
) -> PageContext {
    page_context_with_options(
        live,
        driver,
        events,
        page_id,
        caching,
        suppress_favicon,
        refusals,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper assembling PageContext with optional charset_refetch"
)]
fn page_context_with_options(
    live: &LiveRun,
    driver: &PageDriver,
    events: &PageEvents,
    page_id: watch::Receiver<PageId>,
    caching: Option<Arc<Caching>>,
    suppress_favicon: bool,
    refusals: Refusals,
    charset_refetch: Option<Arc<dyn crate::interception::CharsetRefetch>>,
) -> PageContext {
    let session = Arc::new(SessionInterception::new(
        goodfetch_protocol::page::SessionId("session-1".to_owned()),
        None,
        None,
        false,
        false,
        goodfetch_engine::settings::Values::default(),
    ));
    let policy = Policy::new(&["*"], &[] as &[&str]).expect("invariant: `*` is a host pattern");
    let blocking = Blocking {
        never_block: Arc::new(NeverBlock::new()),
        lists: None,
        choices: goodfetch_clean_up_rules::matching::Choices::default(),
        work: goodfetch_counted_work::CountedWork::default(),
    };
    let state = Arc::new(PageState {
        routes: Arc::default(),
        session: Arc::clone(&session.routes),
        own_settings: session.own_settings.clone(),
        failure: LeftFailure::default(),
        session_failure: Arc::clone(&session.failure),
        cosmetic: None,
        engine_requests: EngineRequests {
            policy: policy.clone(),
            blocking: blocking.clone(),
            signing: None,
            send_gpc_header: false,
            caching: caching.clone(),
            trace: None,
        },
        navigation: PendingNavigation::default(),
        navigating: None,
        files: Mutex::new(None),
        own: Mutex::new(None),
        lists_on: false,
        filter_lists_off: AtomicBool::new(false),
        lists_version: None,
        scriptlets: None,
        retrying: AtomicBool::new(false),
        navigation_cache_hit: AtomicBool::new(false),
        navigation_observations: Mutex::new(std::collections::VecDeque::new()),
        lists_blocked: AtomicU64::new(0),
        lists_blocked_watermark: AtomicU64::new(0),
        document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
        has_document_list_blocks: AtomicBool::new(false),
        reset_generation: AtomicU64::new(0),
        lists_blocked_wall: AtomicU64::new(0),
        removed_fields: StaticAtomicU16::new(0),
        learned: Arc::new(Learned::default()),
        hook_blocked: Mutex::new(Vec::new()),
        has_hook_blocks: AtomicBool::new(false),
        on_document: None,
        charset_refetch,
        bodies: events.bodies(),
        discovery: Mutex::new(None),
        caching,
        pending_cache: Mutex::new(None),
        wall_refetch: Mutex::new(None),
        set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
        blocks: Arc::new(crate::blocks::NoBlocks),
        fetch_wanted: AtomicBool::new(true),
        fetch_active: tokio::sync::OnceCell::from(()),
        deferred_driver: Mutex::new(None),
        deferred_frames: Mutex::new(crate::interception::DeferredFrames {
            fetch_enabled: true,
            frames: Vec::new(),
        }),
        suppress_favicon,
        no_cache_store: Arc::clone(&session.no_cache_store),
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    });
    let run = RunPowers::new(
        live.run.identity.clone(),
        live.run.state.clone(),
        live.run.trace.clone(),
        live.run.warnings.clone(),
        live.run.keys.secrets().clone(),
        live.run.governor.clone(),
    );
    PageContext::new(
        driver.clone(),
        Sender::Page(page_id),
        state,
        Answers::default(),
        policy,
        blocking,
        refusals,
        run,
    )
}

fn with_harness<T, F, Fut>(
    settings: Map<String, Value>,
    with_gate: bool,
    with_caching: bool,
    body: F,
) -> T
where
    F: FnOnce(Harness) -> Fut,
    Fut: std::future::Future<Output = (Harness, T)>,
{
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, settings).await;
        let caching = if with_caching {
            live.run.identity.settings().and_then(|resolved| {
                Caching::of(
                    live.run
                        .engine
                        .response_source_for(live.run.identity.id(), resolved.resolved()),
                    "test",
                    live.run.identity.id().clone(),
                    live.run.identity.clock(),
                )
            })
        } else {
            None
        };
        let (driver, played, mut connection) = played_page();
        let driver = if with_gate {
            driver.with_value(
                PageValue::new(BodyReadingGate { refuse: None }, AlwaysHoldLease),
                live.run.identity.clock(),
            )
        } else {
            driver
        };
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let context = page_context(&live, &driver, &events, cell.subscribe(), caching);
        let cdp = CdpPage::of(&driver);
        let loaded = events.listen(PageEventName::Load, false);
        let harness = Harness {
            live,
            events,
            context,
            cdp,
            played,
            loaded,
        };
        let (harness, result) = tokio::select! {
            biased;
            ran = body(harness) => ran,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop(harness);
        drop(driver);
        tokio::join!(engine, connection);
        result
    })
}

fn paused_response_params(
    request_id: &str,
    network_id: &str,
    frame_id: &str,
    url: &str,
    status: u16,
    headers: &[(&str, &str)],
) -> Value {
    let response_headers: Vec<Value> = headers
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    json!({
        "requestId": request_id,
        "request": {
            "url": url,
            "method": "GET",
            "headers": {},
            "initialPriority": "VeryHigh",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
        "frameId": frame_id,
        "resourceType": "Document",
        "responseStatusCode": status,
        "responseStatusText": "OK",
        "responseHeaders": response_headers,
        "networkId": network_id,
    })
}

async fn finish_network(
    played: &mut Played,
    loaded: &mut Listening,
    network_id: &str,
    url: &str,
    headers: &Value,
    encoded_length: f64,
) {
    let batch = [
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": network_id,
                "loaderId": "loader-1",
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": network_id,
                "loaderId": "loader-1",
                "timestamp": 1.0,
                "type": "Document",
                "response": {
                    "url": url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": headers,
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 67.0,
                    "securityState": "neutral",
                },
                "hasExtraInfo": false,
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.loadingFinished",
            json!({
                "requestId": network_id,
                "timestamp": 1.0,
                "encodedDataLength": encoded_length,
            }),
        ),
        event("Page.loadEventFired", json!({ "timestamp": 2.0 })),
    ];
    assert!(played.send(&batch).await);
    assert!(loaded.heard().await.is_some());
}

fn cdp_error(command: &Value, message: &str) -> Value {
    json!({
        "id": command["id"],
        "sessionId": replay::SESSION,
        "error": { "code": -32000, "message": message },
    })
}

async fn reply_body(played: &mut Played, expected_request_id: &str, bytes: &[u8]) {
    let cmd = played.command().await;
    assert_eq!(cmd["method"], "Fetch.getResponseBody");
    assert_eq!(cmd["params"]["requestId"], expected_request_id);
    assert!(
        played
            .send(&[answer(
                &cmd,
                json!({ "body": BASE64.encode(bytes), "base64Encoded": true }),
            )])
            .await
    );
}

async fn reply_body_and_next(played: &mut Played, expected_second: &str, body: Option<&[u8]>) {
    let read = played.command().await;
    assert_eq!(read["method"], "Fetch.getResponseBody");
    let reply = match body {
        Some(bytes) => answer(
            &read,
            json!({ "body": BASE64.encode(bytes), "base64Encoded": true }),
        ),
        None => cdp_error(&read, "no body"),
    };
    assert!(played.send(&[reply]).await);
    ack_command(played, expected_second).await;
}

async fn ack_command(played: &mut Played, expected_method: &str) {
    let cmd = played.command().await;
    assert_eq!(cmd["method"], expected_method);
    assert!(played.send(&[answer(&cmd, json!({}))]).await);
}

async fn expect_unstaged_fallback(
    events: &PageEvents,
    played: &mut Played,
    network_id: &str,
) -> bool {
    let deadline = events
        .wait_deadline(Some(Some(5_000)))
        .expect("invariant: five seconds is a valid wait");
    let (result, fell_back) =
        tokio::join!(events.body(network_id, Form::Catalog, deadline), async {
            let command = played.command().await;
            assert_eq!(command["method"], "Network.getResponseBody");
            assert!(played.send(&[cdp_error(&command, "evicted")]).await);
            true
        });
    assert_eq!(result.expect_err("unstaged").code(), "body_unavailable");
    fell_back
}

/// `stage_response_body` skips iframe documents when nothing wants them (F3),
/// enforces post-read `network.max_body_size` on chunked bodies (F1), and
/// reads coded responses whose compressed `Content-Length` exceeds the limit
/// while decoded bytes fit (F6).
#[test]
fn stage_response_body_enforces_post_read_limits_skips_iframes_and_reads_coded() {
    let mut settings = Map::new();
    settings.insert("network".to_owned(), json!({ "max_body_size": 8 }));

    let (oversize_code, coded_bytes) = with_harness(settings, false, false, |mut h| async move {
        let iframe = h
            .paused(
                "fetch-iframe",
                "net-iframe",
                "iframe-1",
                "https://site.test/iframe",
                200,
                &[],
            )
            .await;
        h.context.stage_response_body(&iframe).await;

        let huge = h
            .paused(
                "fetch-huge",
                "net-huge",
                replay::FRAME,
                "https://site.test/chunked",
                200,
                &[],
            )
            .await;
        tokio::join!(
            h.context.stage_response_body(&huge),
            reply_body(&mut h.played, "fetch-huge", b"0123456789abcdef"),
        );
        finish_network(
            &mut h.played,
            &mut h.loaded,
            "net-huge",
            "https://site.test/chunked",
            &json!({}),
            80.0,
        )
        .await;
        let oversize_code = h
            .events
            .body("net-huge", Form::Catalog, h.deadline())
            .await
            .expect_err("oversize chunked body must fail")
            .code()
            .to_owned();

        let coded = h
            .paused(
                "fetch-coded",
                "net-coded",
                replay::FRAME,
                "https://site.test/coded",
                200,
                &[("Content-Encoding", "gzip"), ("Content-Length", "100")],
            )
            .await;
        tokio::join!(
            h.context.stage_response_body(&coded),
            reply_body(&mut h.played, "fetch-coded", b"tiny"),
        );
        let coded_bytes = h
            .finish_and_read_bytes(
                "net-coded",
                "https://site.test/coded",
                &json!({ "content-encoding": "gzip", "content-length": "100" }),
                120.0,
            )
            .await;
        (h, (oversize_code, coded_bytes))
    });

    assert_eq!(oversize_code, "response_limit_exceeded");
    assert_eq!(coded_bytes, b"tiny");
}

/// When a `NavigationGate` reads the document body and allows it (without a
/// `DocumentReader`), `responded` issues only ONE `Fetch.getResponseBody` and
/// reuses those bytes for staging (F3).
#[test]
fn responded_with_body_reading_navigation_gate_reads_body_only_once() {
    let body_bytes = with_harness(Map::new(), true, false, |mut h| async move {
        let paused = h
            .paused(
                "fetch-gated",
                "net-gated",
                replay::FRAME,
                "https://site.test/shift-jis",
                200,
                &[("Content-Type", "text/html; charset=shift_jis")],
            )
            .await;
        tokio::join!(
            h.context.responded(&paused),
            reply_body_and_next(&mut h.played, "Fetch.continueResponse", Some(&SHIFT_JIS)),
        );
        let bytes = h
            .finish_and_read_bytes(
                "net-gated",
                "https://site.test/shift-jis",
                &json!({ "content-type": "text/html; charset=shift_jis" }),
                64.0,
            )
            .await;
        (h, bytes)
    });

    assert_eq!(body_bytes, SHIFT_JIS);
}

/// `read_document` does not stage the site's raw body when `Reading::Stop`
/// stops navigation or when `Fetch.getResponseBody` returns `Missing`, and
/// stages wire bytes on `Reading::Charset` (F2).
#[test]
fn read_document_respects_stop_missing_and_charset_staging() {
    let (stop_fell_back, missing_fell_back, charset_bytes) =
        with_harness(Map::new(), false, false, |mut h| async move {
            let stop_reader = Reader::new(ScriptedReader {
                after_body: Reading::Stop,
            });
            let stop_paused = h
                .paused(
                    "fetch-stop",
                    "net-stop",
                    replay::FRAME,
                    "https://site.test/stop",
                    200,
                    &[("Content-Type", "application/octet-stream")],
                )
                .await;
            tokio::join!(
                h.context
                    .read_document(&stop_reader, &stop_paused, 200, false, None, None),
                reply_body_and_next(&mut h.played, "Fetch.fulfillRequest", Some(&SHIFT_JIS)),
            );
            finish_network(
                &mut h.played,
                &mut h.loaded,
                "net-stop",
                "https://site.test/stop",
                &json!({}),
                64.0,
            )
            .await;
            let stop_fell_back =
                expect_unstaged_fallback(&h.events, &mut h.played, "net-stop").await;

            let charset_reader = Reader::new(ScriptedReader {
                after_body: Reading::Charset("shift_jis".to_owned()),
            });
            let missing_paused = h
                .paused(
                    "fetch-missing",
                    "net-missing",
                    replay::FRAME,
                    "https://site.test/missing",
                    200,
                    &[("Content-Type", "text/html")],
                )
                .await;
            tokio::join!(
                h.context
                    .read_document(&charset_reader, &missing_paused, 200, false, None, None),
                reply_body_and_next(&mut h.played, "Fetch.fulfillRequest", None),
            );
            finish_network(
                &mut h.played,
                &mut h.loaded,
                "net-missing",
                "https://site.test/missing",
                &json!({}),
                64.0,
            )
            .await;
            let missing_fell_back =
                expect_unstaged_fallback(&h.events, &mut h.played, "net-missing").await;

            let charset_paused = h
                .paused(
                    "fetch-charset",
                    "net-charset",
                    replay::FRAME,
                    "https://site.test/charset",
                    200,
                    &[("Content-Type", "text/html")],
                )
                .await;
            tokio::join!(
                h.context
                    .read_document(&charset_reader, &charset_paused, 200, false, None, None),
                reply_body_and_next(&mut h.played, "Fetch.fulfillRequest", Some(&SHIFT_JIS)),
            );
            let charset_bytes = h
                .finish_and_read_bytes("net-charset", "https://site.test/charset", &json!({}), 64.0)
                .await;
            (h, (stop_fell_back, missing_fell_back, charset_bytes))
        });

    assert!(stop_fell_back);
    assert!(missing_fell_back);
    assert_eq!(charset_bytes, SHIFT_JIS);
}

/// Cache hits (`serve`), 304 revalidations (`answer`), and `route.fetch` +
/// continue (`send_on_fetched` for both `Taken::Body` and `Taken::Nothing`)
/// stage decoded wire bytes before answering CDP (F5).
#[test]
fn fulfilled_paths_stage_wire_bytes_for_cache_revalidation_and_route_fetch() {
    let bodies = with_harness(Map::new(), false, false, |mut h| async move {
        let head = ResponseHead {
            status: 200,
            headers: vec![(
                "content-type".to_owned(),
                "text/html; charset=shift_jis".to_owned(),
            )],
        };

        let held_serve = Held {
            paused: h
                .paused(
                    "f1",
                    "n1",
                    replay::FRAME,
                    "https://site.test/serve",
                    200,
                    &[],
                )
                .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let (served, ()) = tokio::join!(
            h.context.serve(&held_serve, head.clone(), &SHIFT_JIS),
            ack_command(&mut h.played, "Fetch.fulfillRequest"),
        );
        assert!(served);

        let reval = h
            .paused(
                "f2",
                "n2",
                replay::FRAME,
                "https://site.test/reval",
                304,
                &[],
            )
            .await;
        let (answered, ()) = tokio::join!(
            h.context
                .answer_with_observation(&reval, "GET", true, head, &SHIFT_JIS, None),
            ack_command(&mut h.played, "Fetch.fulfillRequest"),
        );
        assert!(answered);

        let held_body = Held {
            paused: h
                .paused("f3", "n3", replay::FRAME, "https://site.test/fb", 200, &[])
                .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let taken_body = Taken::Body {
            status: 200,
            headers: Vec::new(),
            body: Bytes::from_static(&SHIFT_JIS),
            body_base64: data_encoding::BASE64.encode(&SHIFT_JIS),
        };
        tokio::join!(
            h.context.send_on_fetched(&held_body, &taken_body, None),
            ack_command(&mut h.played, "Fetch.fulfillRequest"),
        );

        let held_nothing = Held {
            paused: h
                .paused("f4", "n4", replay::FRAME, "https://site.test/fn", 200, &[])
                .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let taken_nothing = Taken::Nothing(Some(StagedBody::Whole(Bytes::from_static(&SHIFT_JIS))));
        tokio::join!(
            h.context
                .send_on_fetched(&held_nothing, &taken_nothing, None),
            ack_command(&mut h.played, "Fetch.continueResponse"),
        );

        let mut results = Vec::new();
        for (net_id, url) in [
            ("n1", "https://site.test/serve"),
            ("n2", "https://site.test/reval"),
            ("n3", "https://site.test/fb"),
            ("n4", "https://site.test/fn"),
        ] {
            results.push(h.finish_and_read_bytes(net_id, url, &json!({}), 64.0).await);
        }
        (h, results)
    });

    for body in bodies {
        assert_eq!(body, SHIFT_JIS);
    }
}

/// Under caching, a response body shorter than its declared `Content-Length`
/// stages `StagedBody::Cut` so `LoadingFinished` marks `Ended::Cut` ->
/// `response_truncated` (F2).
#[test]
fn answered_from_store_short_body_stages_cut_and_raises_response_truncated() {
    let mut settings = Map::new();
    settings.insert("cache".to_owned(), json!({ "mode": "revalidate" }));

    let code = with_harness(settings, false, true, |mut h| async move {
        let url = "https://site.test/short-cached";
        let paused = h
            .paused(
                "fetch-short",
                "net-short",
                replay::FRAME,
                url,
                200,
                &[
                    ("Content-Length", "100"),
                    ("Content-Encoding", "identity"),
                    ("Cache-Control", "max-age=60"),
                ],
            )
            .await;
        let storing = Storing {
            network_id: paused.network_id().cloned(),
            request: goodfetch_engine::response_cache::CacheRequest::new(
                "GET",
                &url::Url::parse(url).expect("valid url"),
                &[],
                Bytes::new(),
            ),
            kept_out: None,
            stale: None,
            navigation: true,
            scope: EntryScope::default(),
            no_cache_store: false,
        };
        tokio::join!(
            h.context.stored_or_sent_on(&paused, Some(storing), None),
            reply_body_and_next(&mut h.played, "Fetch.continueResponse", Some(b"short")),
        );
        finish_network(
            &mut h.played,
            &mut h.loaded,
            "net-short",
            url,
            &json!({ "content-length": "100", "content-encoding": "identity" }),
            120.0,
        )
        .await;
        let code = h
            .events
            .body("net-short", Form::Catalog, h.deadline())
            .await
            .expect_err("short cached body must fail with response_truncated")
            .code()
            .to_owned();
        (h, code)
    });

    assert_eq!(code, "response_truncated");
}

#[derive(Debug, Default)]
struct RecordingLatencyGate {
    admitted: Mutex<Vec<(String, crate::page_value::NavigationKind)>>,
    sent: Mutex<Vec<String>>,
    answered: Mutex<Vec<(String, std::time::Duration)>>,
}

impl NavigationGate for RecordingLatencyGate {
    fn admit<'a>(&'a self, navigation: &'a Navigation) -> Admission<'a> {
        self.admitted
            .lock()
            .push((navigation.url.clone(), navigation.kind));
        Box::pin(async { Ok(Permit::unlimited()) })
    }

    fn sending<'a>(&'a self, url: &'a str) -> crate::page_value::Sending<'a> {
        self.sent.lock().push(url.to_owned());
        Box::pin(async {})
    }

    fn answered<'a>(
        &'a self,
        url: &'a str,
        latency: std::time::Duration,
    ) -> crate::page_value::Answered<'a> {
        self.answered.lock().push((url.to_owned(), latency));
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(async { Ok(()) })
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct SharedLatencyGate(Arc<RecordingLatencyGate>);

impl NavigationGate for SharedLatencyGate {
    fn admit<'a>(&'a self, navigation: &'a Navigation) -> Admission<'a> {
        self.0.admit(navigation)
    }

    fn sending<'a>(&'a self, url: &'a str) -> crate::page_value::Sending<'a> {
        self.0.sending(url)
    }

    fn answered<'a>(
        &'a self,
        url: &'a str,
        latency: std::time::Duration,
    ) -> crate::page_value::Answered<'a> {
        NavigationGate::answered(&*self.0, url, latency)
    }

    fn judge_document<'a>(&'a self, response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        self.0.judge_document(response)
    }

    fn reads_document_body(&self) -> bool {
        self.0.reads_document_body()
    }
}

async fn send_paused(cdp: &CdpPage, played: &mut Played, params: Value) -> PausedRequest {
    let mut stream = cdp.paused_events(false);
    assert!(played.send(&[event("Fetch.requestPaused", params)]).await);
    let Some(InterceptionEvent::Paused(paused)) = stream.next().await else {
        panic!("expected requestPaused");
    };
    paused
}

fn paused_request_params(req_id: &str, net_id: &str, target: &str) -> Value {
    json!({
        "requestId": req_id,
        "networkId": net_id,
        "frameId": replay::FRAME,
        "resourceType": "Document",
        "request": {
            "url": target,
            "method": "GET",
            "headers": {},
            "initialPriority": "VeryHigh",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
    })
}

/// The pipeline measures send-to-response latency on the Run's clock and
/// reports the concrete duration through `NavigationGate::answered` (#1621).
#[test]
fn navigation_gate_receives_measured_answered_latency() {
    let latency = std::time::Duration::from_millis(250);
    let answered = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let gate = Arc::new(RecordingLatencyGate::default());
        let value = PageValue::new(SharedLatencyGate(Arc::clone(&gate)), AlwaysHoldLease);
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_value(value, live.run.identity.clock());
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let context = page_context(&live, &driver, &events, cell.subscribe(), None);
        let cdp = CdpPage::of(&driver);
        let url = "https://pacing.test/articles/1";

        let run_case = async {
            let req = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-1", "net-1", url),
            )
            .await;
            tokio::join!(
                context.intercept(req, false),
                ack_command(&mut played, "Fetch.continueRequest"),
            );

            tokio::time::advance(latency).await;

            let resp = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "req-1",
                    "net-1",
                    replay::FRAME,
                    url,
                    200,
                    &[("Content-Type", "text/html")],
                ),
            )
            .await;
            tokio::join!(
                context.responded(&resp),
                reply_body_and_next(
                    &mut played,
                    "Fetch.continueResponse",
                    Some(b"<html></html>")
                ),
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        let answered = gate.answered.lock().clone();
        drop((context, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
        answered
    });

    assert_eq!(
        answered,
        vec![("https://pacing.test/articles/1".to_owned(), latency)]
    );
}

/// Only the first main-frame request of a crawl request's own fetch is marked
/// `NavigationKind::OwnDocument`, and its immediate post-`continueRequest`
/// `NavigationGate::sending` is skipped so `Gate::admit`'s lead settlement is
/// never duplicated (#1621).
#[test]
fn navigation_gate_marks_own_document_once_and_skips_duplicate_sending() {
    use crate::page_value::NavigationKind;

    let (admitted, sent) = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let gate = Arc::new(RecordingLatencyGate::default());
        let value = PageValue::new(SharedLatencyGate(Arc::clone(&gate)), AlwaysHoldLease);
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_value(value, live.run.identity.clock());
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let context = page_context(&live, &driver, &events, cell.subscribe(), None);
        let cdp = CdpPage::of(&driver);
        let url = "https://pacing.test/articles/1";
        assert!(context.state.set_own(
            crate::page_value::OwnFetch {
                url,
                method: "GET",
                headers: None,
                body: None,
                bypass_cache: false,
                filter_lists_off: false,
                page_reuse: false,
                attempt: None,
            },
            None,
        ));

        let run_case = async {
            let first_req = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-1", "net-1", url),
            )
            .await;
            tokio::join!(
                context.intercept(first_req, false),
                ack_command(&mut played, "Fetch.continueRequest"),
            );

            // A second non-redirect navigation while `own` is still set (e.g. a
            // script navigation) must NOT reuse `OwnDocument` and MUST notify `sending`.
            let second_req = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-2", "net-2", "https://pacing.test/articles/2"),
            )
            .await;
            tokio::join!(
                context.intercept(second_req, false),
                ack_command(&mut played, "Fetch.continueRequest"),
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        let admitted = gate.admitted.lock().clone();
        let sent = gate.sent.lock().clone();
        drop((context, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
        (admitted, sent)
    });

    assert_eq!(
        admitted,
        vec![
            (
                "https://pacing.test/articles/1".to_owned(),
                NavigationKind::OwnDocument
            ),
            (
                "https://pacing.test/articles/2".to_owned(),
                NavigationKind::Document
            ),
        ]
    );
    assert_eq!(sent, vec!["https://pacing.test/articles/2".to_owned()]);
}

/// `route.fetch()` on a gated main-frame navigation reports send-to-response
/// latency through `NavigationGate::answered` and removes the `sent_at` entry
/// (#1621).
#[test]
fn route_fetch_on_gated_navigation_reports_answered_and_clears_sent_at() {
    let latency = std::time::Duration::from_millis(175);
    let answered = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let gate = Arc::new(RecordingLatencyGate::default());
        let value = PageValue::new(SharedLatencyGate(Arc::clone(&gate)), AlwaysHoldLease);
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_value(value, live.run.identity.clock());
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let context = page_context(&live, &driver, &events, cell.subscribe(), None);
        let cdp = CdpPage::of(&driver);
        let url = "https://pacing.test/articles/fetch";

        let run_case = async {
            let req = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-fetch", "net-fetch", url),
            )
            .await;
            let mut held = Held {
                paused: req,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut stage = Stage::Unanswered;
            let route_id = RouteId("route-1".to_owned());

            let act_fut = context.act(
                &mut held,
                &route_id,
                &mut stage,
                Answer::Fetch(Overrides::default()),
            );
            let cdp_fut = async {
                ack_command(&mut played, "Fetch.continueRequest").await;
                tokio::time::advance(latency).await;
                let resp = send_paused(
                    &cdp,
                    &mut played,
                    paused_response_params(
                        "req-fetch",
                        "net-fetch",
                        replay::FRAME,
                        url,
                        200,
                        &[("Content-Type", "text/html")],
                    ),
                )
                .await;
                let waiting = context
                    .in_flight
                    .take_fetching(resp.id())
                    .expect("Answer::Fetch must register a response waiter");
                let _ = waiting.response.send(resp);
                let take = played.command().await;
                assert_eq!(take["method"], "Fetch.takeResponseBodyAsStream");
                assert!(
                    played
                        .send(&[answer(&take, json!({ "stream": "stream-1" }))])
                        .await
                );
                let read = played.command().await;
                assert_eq!(read["method"], "IO.read");
                assert!(
                    played
                        .send(&[answer(
                            &read,
                            json!({ "data": "<html></html>", "eof": true })
                        )])
                        .await
                );
                ack_command(&mut played, "IO.close").await;
            };
            let ((reply, routed), ()) = tokio::join!(act_fut, cdp_fut);
            assert!(reply.is_ok(), "route.fetch must succeed: {reply:?}");
            assert!(routed.is_none());

            // A follow-up response event for the same `req-fetch` must not
            // report latency a second time, proving `act_fetch` cleared `sent_at`.
            tokio::time::advance(std::time::Duration::from_millis(50)).await;
            let followup = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "req-fetch",
                    "net-fetch",
                    replay::FRAME,
                    url,
                    200,
                    &[("Content-Type", "text/html")],
                ),
            )
            .await;
            tokio::join!(
                context.responded(&followup),
                reply_body_and_next(
                    &mut played,
                    "Fetch.continueResponse",
                    Some(b"<html></html>"),
                ),
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        let answered = gate.answered.lock().clone();
        drop((context, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
        answered
    });

    assert_eq!(
        answered,
        vec![("https://pacing.test/articles/fetch".to_owned(), latency)]
    );
}

/// Builds a `PageState` in clean non-`Fetch` mode (uninitialized
/// `fetch_active`) with `driver` retained in `deferred_driver` and any initial
/// out-of-process `deferred_frames`.
fn clean_non_fetch_state(
    context: &PageContext,
    driver: &PageDriver,
    deferred_frames: Vec<PageDriver>,
) -> Arc<PageState> {
    Arc::new(PageState {
        routes: Arc::default(),
        session: Arc::clone(&context.state.session),
        own_settings: context.state.own_settings.clone(),
        failure: LeftFailure::default(),
        session_failure: Arc::clone(&context.state.session_failure),
        cosmetic: None,
        engine_requests: context.state.engine_requests.clone(),
        navigation: PendingNavigation::default(),
        navigating: None,
        files: Mutex::new(None),
        own: Mutex::new(None),
        lists_on: false,
        filter_lists_off: AtomicBool::new(false),
        lists_version: None,
        scriptlets: None,
        retrying: AtomicBool::new(false),
        navigation_cache_hit: AtomicBool::new(false),
        navigation_observations: Mutex::new(std::collections::VecDeque::new()),
        lists_blocked: AtomicU64::new(0),
        lists_blocked_watermark: AtomicU64::new(0),
        document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
        has_document_list_blocks: AtomicBool::new(false),
        reset_generation: AtomicU64::new(0),
        lists_blocked_wall: AtomicU64::new(0),
        removed_fields: StaticAtomicU16::new(0),
        learned: Arc::new(Learned::default()),
        hook_blocked: Mutex::new(Vec::new()),
        has_hook_blocks: AtomicBool::new(false),
        on_document: None,
        charset_refetch: None,
        bodies: crate::page_events::PageBodies::default(),
        discovery: Mutex::new(None),
        caching: None,
        pending_cache: Mutex::new(None),
        wall_refetch: Mutex::new(None),
        set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
        blocks: Arc::new(crate::blocks::NoBlocks),
        fetch_wanted: AtomicBool::new(false),
        fetch_active: tokio::sync::OnceCell::new(),
        deferred_driver: Mutex::new(Some(driver.clone())),
        deferred_frames: Mutex::new(crate::interception::DeferredFrames {
            fetch_enabled: false,
            frames: deferred_frames,
        }),
        suppress_favicon: false,
        no_cache_store: Arc::clone(&context.state.no_cache_store),
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    })
}

fn non_fetch_redirect_events() -> [Value; 2] {
    [
        json!({
            "method": "Network.requestWillBeSent",
            "sessionId": replay::SESSION,
            "params": {
                "requestId": "net-redir-1",
                "loaderId": "loader-1",
                "documentURL": "https://example.test/start",
                "request": {
                    "url": "https://example.test/start",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin"
                },
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": true,
                "type": "Document",
                "frameId": replay::FRAME
            }
        }),
        json!({
            "method": "Network.responseReceivedExtraInfo",
            "sessionId": replay::SESSION,
            "params": {
                "requestId": "net-redir-1",
                "blockedCookies": [],
                "headers": { "Location": "file:///etc/passwd" },
                "resourceIPAddressSpace": "Public",
                "statusCode": 302
            }
        }),
    ]
}

/// Regression for M3 + S-1 (#1895): when `pipeline::dispatch` runs on a clean
/// relayed page without `Fetch.enable` (`fetch_active` uninitialized),
/// non-`Fetch` handlers still enforce `NavigationScheduled` scheme refusals,
/// `NavigationStarted`/`Loaded` pending-navigation tracking, and 3xx non-HTTP
/// `Location` redirect scheme refusals via `Network.requestWillBeSent` and
/// `Network.responseReceivedExtraInfo`.
#[test]
fn clean_non_fetch_dispatch_enforces_scheduled_schemes_pending_navigations_and_3xx_redirects() {
    goodfetch_test_support::runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-clean".to_owned()));
        let page_events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let events = cdp.paused_events(true);

        let context = page_context(&live, &driver, &page_events, cell.subscribe(), None);
        let state = clean_non_fetch_state(&context, &driver, Vec::new());
        let pending = super::Pending::default();
        pending.join(&state);
        let clean_context = Arc::new(PageContext::new(
            driver.clone(),
            Sender::Page(cell.subscribe()),
            Arc::clone(&state),
            Answers::default(),
            context.policy.clone(),
            context.blocking.clone(),
            Refusals::default(),
            context.run.clone(),
        ));
        live.run
            .identity
            .spawn(Arc::clone(&clean_context).dispatch(events));

        let run_case = async {
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.frameStartedNavigating",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "url": "https://example.test/",
                            "loaderId": "loader-1",
                            "navigationType": "differentDocument"
                        }
                    })])
                    .await
            );
            driver.after_events(async {}).await;
            tokio::task::yield_now().await;
            assert!(pending.any(), "navigation_pending must be true");

            assert!(
                played
                    .send(&[json!({
                        "method": "Page.frameScheduledNavigation",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "delay": 0.0,
                            "reason": "metaTagRefresh",
                            "url": "file:///etc/passwd"
                        }
                    })])
                    .await
            );
            driver.after_events(async {}).await;
            tokio::task::yield_now().await;
            let scheduled_err = lock(&state.failure)
                .take()
                .expect("scheduled file:// navigation must leave egress_refused");
            assert_eq!(scheduled_err.code(), "egress_refused");

            assert!(played.send(&non_fetch_redirect_events()).await);
            driver.after_events(async {}).await;
            tokio::task::yield_now().await;
            let redirect_err = lock(&state.failure)
                .take()
                .expect("3xx redirect to file:// must leave egress_refused");
            assert_eq!(redirect_err.code(), "egress_refused");

            assert!(
                played
                    .send(&[json!({
                        "method": "Page.loadEventFired",
                        "sessionId": replay::SESSION,
                        "params": { "timestamp": 2.0 }
                    })])
                    .await
            );
            driver.after_events(async {}).await;
            tokio::task::yield_now().await;
            assert!(!pending.any(), "Loaded must clear navigation_pending");
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        drop((
            clean_context,
            context,
            page_events,
            cdp,
            driver,
            played,
            live,
        ));
        tokio::join!(engine, connection);
    });
}

/// Regression for C1 (#1895): if `PageState::ensure_fetch()` fails on its first
/// `Fetch.enable` CDP call, `fetch_active` stays uninitialized and
/// `deferred_driver` is preserved so the next `ensure_fetch()` retries
/// `Fetch.enable` and drains any deferred child frames.
#[test]
fn ensure_fetch_retries_after_cdp_error_and_drains_deferred_frames() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-retry".to_owned()));
        let page_events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let child_driver = driver.on_child(goodfetch_cdp::SessionId("frame-session-1".to_owned()));
        let context = page_context(&live, &driver, &page_events, cell.subscribe(), None);
        let state = clean_non_fetch_state(&context, &driver, vec![child_driver]);

        let run_case = async {
            let first = async { state.ensure_fetch().await };
            let cdp_fail = async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Fetch.enable");
                assert!(
                    played
                        .send(&[json!({
                            "id": cmd["id"],
                            "error": { "code": -32000, "message": "transient error" }
                        })])
                        .await
                );
            };
            let (first_res, ()) = tokio::join!(first, cdp_fail);
            assert!(
                first_res.is_err(),
                "first ensure_fetch must propagate CDP error"
            );
            assert!(
                !state.is_fetch_active(),
                "fetch_active must remain uninitialized on error"
            );

            let second = async { state.ensure_fetch().await };
            let cdp_ok = async {
                let page_cmd = played.command().await;
                assert_eq!(page_cmd["method"], "Fetch.enable");
                assert_eq!(page_cmd["sessionId"], replay::SESSION);
                assert!(played.send(&[answer(&page_cmd, json!({}))]).await);

                let frame_cmd = played.command().await;
                assert_eq!(frame_cmd["method"], "Fetch.enable");
                assert_eq!(frame_cmd["sessionId"], "frame-session-1");
                assert!(played.send(&[answer(&frame_cmd, json!({}))]).await);
            };
            let (second_res, ()) = tokio::join!(second, cdp_ok);
            assert!(
                second_res.is_ok(),
                "second ensure_fetch must succeed: {second_res:?}"
            );
            assert!(state.is_fetch_active());
            assert!(lock(&state.deferred_frames).fetch_enabled);
            assert!(lock(&state.deferred_frames).frames.is_empty());
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        drop((context, page_events, state, driver, played, live));
        tokio::join!(engine, connection);
    });
}

/// Regression for #4313 (`E8a`): a `waits=true` interception task spawned via
/// [`super::Answering::take`] must exit immediately when its page's `TaskOwner`
/// is cancelled, rather than deadlocking `PageOwner::serve`'s `owner.stop()`
/// while the browser stays open until `Pool::stop()`.
#[test]
fn spawned_answer_stops_when_page_owner_is_cancelled() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let page_tasks = live.run.identity.owner().child();
        let page_identity = live.run.identity.starting_on(&page_tasks);
        let mut answering = super::Answering {
            answers: futures_util::stream::FuturesUnordered::new(),
            run: page_identity,
        };

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        answering.take(true, async move {
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        started_rx
            .await
            .expect("spawned interception answer must start running");

        let stopped = tokio::select! {
            biased;
            result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                page_tasks.stop(),
            ) => result.is_ok(),
            () = &mut engine => panic!("the engine ended before the test"),
        };
        assert!(
            stopped,
            "spawned interception answer must exit when its TaskOwner is cancelled"
        );

        drop((answering, live));
        engine.await;
    });
}

fn paused_subresource_params(
    request_id: &str,
    network_id: &str,
    url: &str,
    resource_type: &str,
) -> Value {
    json!({
        "requestId": request_id,
        "request": {
            "url": url,
            "method": "GET",
            "headers": {},
            "initialPriority": "Low",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
        "frameId": replay::FRAME,
        "resourceType": resource_type,
        "networkId": network_id,
    })
}

#[test]
fn default_favicon_classifier_matches_only_root_http_favicon_subresources() {
    use goodfetch_clean_up_rules::matching::ResourceKind;
    assert!(super::is_default_favicon(
        "https://example.test/favicon.ico",
        ResourceKind::Other,
        "https://example.test/page"
    ));
    assert!(super::is_default_favicon(
        "http://example.test:8080/favicon.ico",
        ResourceKind::Image,
        "http://example.test:8080/articles/1"
    ));
    assert!(!super::is_default_favicon(
        "https://other.test/favicon.ico",
        ResourceKind::Other,
        "https://example.test/page"
    ));
    assert!(!super::is_default_favicon(
        "http://example.test/favicon.ico",
        ResourceKind::Other,
        "https://example.test/page"
    ));
    assert!(!super::is_default_favicon(
        "https://example.test/favicon.ico",
        ResourceKind::Other,
        ""
    ));
    assert!(!super::is_default_favicon(
        "https://example.test/assets/favicon.ico",
        ResourceKind::Other,
        "https://example.test/page"
    ));
    assert!(!super::is_default_favicon(
        "https://example.test/favicon.ico?v=2",
        ResourceKind::Other,
        "https://example.test/page"
    ));
    assert!(!super::is_default_favicon(
        "https://example.test/favicon.ico",
        ResourceKind::Xhr,
        "https://example.test/page"
    ));
    assert!(!super::is_default_favicon(
        "https://example.test/favicon.ico",
        ResourceKind::Document,
        "https://example.test/page"
    ));
    assert!(!super::is_default_favicon(
        "file:///favicon.ico",
        ResourceKind::Other,
        "file:///page.html"
    ));
}

async fn assert_favicon_suppressed(
    cdp: &CdpPage,
    played: &mut Played,
    ctx: &PageContext,
    (req_id, net_id, rtype): (&str, &str, &str),
) {
    let paused = send_paused(
        cdp,
        played,
        paused_subresource_params(req_id, net_id, "https://site.test/favicon.ico", rtype),
    )
    .await;
    let intercept_fut = ctx.intercept(paused, false);
    let cdp_fut = async {
        let cmd = played.command().await;
        assert_eq!(cmd["method"], "Fetch.failRequest");
        assert_eq!(cmd["params"]["requestId"], req_id);
        assert_eq!(cmd["params"]["errorReason"], "BlockedByClient");
        assert!(played.send(&[answer(&cmd, json!({}))]).await);
    };
    tokio::join!(intercept_fut, cdp_fut);
}

async fn assert_continued_params(
    cdp: &CdpPage,
    played: &mut Played,
    ctx: &PageContext,
    params: Value,
) {
    let paused = send_paused(cdp, played, params).await;
    let intercept_fut = ctx.intercept(paused, false);
    let cdp_fut = ack_command(played, "Fetch.continueRequest");
    tokio::join!(intercept_fut, cdp_fut);
}

async fn assert_continued(
    cdp: &CdpPage,
    played: &mut Played,
    ctx: &PageContext,
    (req_id, net_id, url, rtype): (&str, &str, &str, &str),
) {
    assert_continued_params(
        cdp,
        played,
        ctx,
        paused_subresource_params(req_id, net_id, url, rtype),
    )
    .await;
}

fn arm_favicon_route(
    ctx: &PageContext,
    client: goodfetch_engine::client::Client,
) -> crate::interception::routes::Armed {
    let pattern = crate::url_pattern::UrlPattern::glob("**/favicon.ico")
        .expect("invariant: valid glob pattern");
    ctx.state
        .routes
        .arm(crate::interception::routes::Route::new(
            pattern,
            client,
            goodfetch_protocol::jsonrpc::RequestId::Number(1),
        ))
}

async fn assert_non_default_favicons_continue(
    cdp: &CdpPage,
    played: &mut Played,
    ctx: &PageContext,
) {
    for case in [
        (
            "req-subpath",
            "net-subpath",
            "https://site.test/assets/favicon.ico",
            "Image",
        ),
        (
            "req-query",
            "net-query",
            "https://site.test/favicon.ico?v=2",
            "Other",
        ),
        (
            "req-cross-origin",
            "net-cross-origin",
            "https://other.test/favicon.ico",
            "Image",
        ),
        (
            "req-xhr",
            "net-xhr",
            "https://site.test/favicon.ico",
            "Fetch",
        ),
        (
            "req-doc",
            "net-doc",
            "https://site.test/favicon.ico",
            "Document",
        ),
    ] {
        assert_continued(cdp, played, ctx, case).await;
    }

    let mut redirected = paused_subresource_params(
        "req-redirected",
        "net-redirected",
        "https://site.test/favicon.ico",
        "Image",
    );
    redirected["redirectedRequestId"] = json!("req-orig");
    assert_continued_params(cdp, played, ctx, redirected).await;

    let mut post_req = paused_subresource_params(
        "req-post",
        "net-post",
        "https://site.test/favicon.ico",
        "Other",
    );
    post_req["request"]["method"] = json!("POST");
    assert_continued_params(cdp, played, ctx, post_req).await;

    let mut iframe_req = paused_subresource_params(
        "req-iframe",
        "net-iframe",
        "https://site.test/favicon.ico",
        "Other",
    );
    iframe_req["frameId"] = json!("iframe-child");
    assert_continued_params(cdp, played, ctx, iframe_req).await;
}

/// A headless non-stealth pool page (`suppress_favicon = true`) suppresses
/// Chromium's implicit same-origin main-frame `GET /favicon.ico` subresource
/// probes with `Fetch.failRequest { errorReason: "BlockedByClient" }` and
/// records zero filter-list blocks or refusals, while letting non-default URLs,
/// cross-origin, redirected, non-`GET`, iframe, XHR fetches, main-frame
/// navigations, and non-suppressing pages pass through (#2100).
#[test]
fn suppress_favicon_fails_default_favicon_without_refusal_and_passes_other_requests() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-favicon".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let suppressed_ctx = page_context_with_favicon(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            None,
            true,
            Refusals::default(),
        )
        .with_document("https://site.test/page");
        let normal_ctx = page_context_with_favicon(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            None,
            false,
            Refusals::default(),
        )
        .with_document("https://site.test/page");

        let run_case = async {
            for case in [
                ("req-fav-other", "net-fav-other", "Other"),
                ("req-fav-img", "net-fav-img", "Image"),
            ] {
                assert_favicon_suppressed(&cdp, &mut played, &suppressed_ctx, case).await;
            }
            assert_eq!(
                suppressed_ctx
                    .state
                    .lists_blocked
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            assert_non_default_favicons_continue(&cdp, &mut played, &suppressed_ctx).await;
            assert_continued(
                &cdp,
                &mut played,
                &normal_ctx,
                (
                    "req-normal",
                    "net-normal",
                    "https://site.test/favicon.ico",
                    "Other",
                ),
            )
            .await;
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        drop((
            suppressed_ctx,
            normal_ctx,
            cdp,
            events,
            driver,
            played,
            live,
        ));
        tokio::join!(engine, connection);
    });
}

fn network_failed_events(net_id: &str, doc_url: &str, url: &str) -> Vec<Value> {
    vec![
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": net_id,
                "loaderId": "loader-1",
                "documentURL": doc_url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "Low",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 1.0,
                "wallTime": 1.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Other",
                "frameId": replay::FRAME,
            }),
        ),
        event(
            "Network.loadingFailed",
            json!({
                "requestId": net_id,
                "timestamp": 1.1,
                "type": "Other",
                "errorText": "net::ERR_BLOCKED_BY_CLIENT",
            }),
        ),
    ]
}

/// Step 3 egress checks still run before `suppress_favicon` so a disallowed or
/// private-IP `/favicon.ico` still records `egress_refused` instead of being
/// silently swallowed (#2100).
#[test]
fn suppress_favicon_still_records_egress_refused_for_private_ip_favicon() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-favicon-egress".to_owned()));
        let refusals = Refusals::default();
        let events = PageEvents::start(
            cell.subscribe(),
            driver.clone(),
            crate::sessions::events_run(&live.run),
            live.events.clone(),
            refusals.clone(),
            goodfetch_engine::deadline::Deadline::of_resolved(
                live.run
                    .identity
                    .settings()
                    .map(goodfetch_engine::settings::RunSettings::resolved),
                &goodfetch_protocol::settings::TIMEOUT_WAIT,
            ),
            PageEventsOptions::default(),
        );
        let mut failed_events = events.listen(PageEventName::RequestFailed, false);
        let cdp = CdpPage::of(&driver);
        let suppressed_ctx = page_context_with_favicon(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            None,
            true,
            refusals,
        )
        .with_document("http://127.0.0.1/page");

        let run_case = async {
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_subresource_params(
                    "req-priv-fav",
                    "net-priv-fav",
                    "http://127.0.0.1/favicon.ico",
                    "Other",
                ),
            )
            .await;
            let cdp_fut = async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Fetch.failRequest");
                assert_eq!(cmd["params"]["requestId"], "req-priv-fav");
                assert_eq!(cmd["params"]["errorReason"], "BlockedByClient");
                assert!(played.send(&[answer(&cmd, json!({}))]).await);
            };
            tokio::join!(suppressed_ctx.intercept(paused, false), cdp_fut);

            let net_events = network_failed_events(
                "net-priv-fav",
                "http://127.0.0.1/page",
                "http://127.0.0.1/favicon.ico",
            );
            assert!(played.send(&net_events).await);
            let data = failed_events
                .heard()
                .await
                .expect("egress-refused favicon must emit RequestFailed");
            assert_eq!(
                data["failure"]["error"]["code"], "egress_refused",
                "private-IP favicon must record egress_refused, got {data}"
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        drop((
            failed_events,
            suppressed_ctx,
            cdp,
            events,
            driver,
            played,
            live,
        ));
        tokio::join!(engine, connection);
    });
}

/// Even when `suppress_favicon = true`, a real user `route.fulfill` armed on
/// the page's route table wins over default `/favicon.ico` suppression through
/// `intercept()` (#2100).
#[test]
fn suppress_favicon_lets_user_route_fulfill_win() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (mut live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-favicon-fulfill".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let suppressed_ctx = page_context_with_favicon(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            None,
            true,
            Refusals::default(),
        )
        .with_document("https://site.test/page");
        let armed = arm_favicon_route(&suppressed_ctx, live.client.clone());

        let run_case = async {
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_subresource_params(
                    "req-routed-fulfill",
                    "net-routed-fulfill",
                    "https://site.test/favicon.ico",
                    "Other",
                ),
            )
            .await;
            let handler_and_cdp = async {
                let asked = live
                    .asked
                    .recv()
                    .await
                    .expect("armed route must receive route.handle");
                assert_eq!(asked["method"], "route.handle");
                let route_id = RouteId(
                    asked["params"]["route_id"]
                        .as_str()
                        .expect("route.handle carries route_id")
                        .to_owned(),
                );
                let fulfill = Answer::Fulfill(crate::interception::answers::Fulfillment {
                    status: 200,
                    headers: std::collections::BTreeMap::new(),
                    body: String::new(),
                });
                let deliver = suppressed_ctx
                    .answers
                    .deliver(&route_id, fulfill)
                    .expect("route slot must accept fulfill answer");
                let (reply, ()) =
                    tokio::join!(deliver, ack_command(&mut played, "Fetch.fulfillRequest"),);
                assert!(reply.is_ok(), "user route.fulfill must win: {reply:?}");
                assert!(
                    live.replies
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": asked["id"],
                            "result": {},
                        }))
                        .is_ok()
                );
            };
            tokio::join!(suppressed_ctx.intercept(paused, false), handler_and_cdp);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        drop((armed, suppressed_ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
}

async fn drive_route_fetch_cdp(
    cdp: &CdpPage,
    played: &mut Played,
    ctx: &PageContext,
    req_id: &str,
    net_id: &str,
    url: &str,
) {
    ack_command(played, "Fetch.continueRequest").await;
    let resp = send_paused(
        cdp,
        played,
        paused_response_params(
            req_id,
            net_id,
            replay::FRAME,
            url,
            200,
            &[("Content-Type", "image/x-icon")],
        ),
    )
    .await;
    let waiting = ctx
        .in_flight
        .take_fetching(resp.id())
        .expect("route.fetch must register response waiter");
    let _ = waiting.response.send(resp);
    let take = played.command().await;
    assert_eq!(take["method"], "Fetch.takeResponseBodyAsStream");
    assert!(
        played
            .send(&[answer(&take, json!({ "stream": "s1" }))])
            .await
    );
    let read = played.command().await;
    assert_eq!(read["method"], "IO.read");
    assert!(
        played
            .send(&[answer(&read, json!({ "data": "", "eof": true }))])
            .await
    );
    ack_command(played, "IO.close").await;
}

fn empty_ok_fulfill() -> Answer {
    Answer::Fulfill(crate::interception::answers::Fulfillment {
        status: 200,
        headers: std::collections::BTreeMap::new(),
        body: String::new(),
    })
}

async fn finish_route_fetch(
    ctx: &PageContext,
    played: &mut Played,
    route_id: &RouteId,
    replies: &tokio::sync::mpsc::UnboundedSender<Value>,
    rpc_id: Value,
) {
    let finish_deliver = ctx
        .answers
        .deliver(route_id, empty_ok_fulfill())
        .expect("route slot must accept post-fetch fulfill");
    let (finish_reply, ()) =
        tokio::join!(finish_deliver, ack_command(played, "Fetch.fulfillRequest"),);
    assert!(
        finish_reply.is_ok(),
        "post-fetch fulfill must succeed: {finish_reply:?}"
    );
    assert!(
        replies
            .send(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": {} }))
            .is_ok()
    );
}

/// Even when `suppress_favicon = true`, a real user `route.fetch` armed on the
/// page's route table wins over default `/favicon.ico` suppression through
/// `intercept()` (#2100).
#[test]
fn suppress_favicon_lets_user_route_fetch_win() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (mut live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-favicon-fetch".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let suppressed_ctx = page_context_with_favicon(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            None,
            true,
            Refusals::default(),
        )
        .with_document("https://site.test/page");
        let armed = arm_favicon_route(&suppressed_ctx, live.client.clone());

        let run_case = async {
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_subresource_params(
                    "req-routed-fetch",
                    "net-routed-fetch",
                    "https://site.test/favicon.ico",
                    "Other",
                ),
            )
            .await;
            let handler_and_cdp = async {
                let asked = live
                    .asked
                    .recv()
                    .await
                    .expect("armed route must receive route.handle");
                assert_eq!(asked["method"], "route.handle");
                let route_id = RouteId(
                    asked["params"]["route_id"]
                        .as_str()
                        .expect("route.handle carries route_id")
                        .to_owned(),
                );
                let fetch_deliver = suppressed_ctx
                    .answers
                    .deliver(&route_id, Answer::Fetch(Overrides::default()))
                    .expect("route slot must accept fetch answer");
                let (fetch_reply, ()) = tokio::join!(
                    fetch_deliver,
                    drive_route_fetch_cdp(
                        &cdp,
                        &mut played,
                        &suppressed_ctx,
                        "req-routed-fetch",
                        "net-routed-fetch",
                        "https://site.test/favicon.ico",
                    ),
                );
                assert!(
                    fetch_reply.is_ok(),
                    "user route.fetch must win: {fetch_reply:?}"
                );
                finish_route_fetch(
                    &suppressed_ctx,
                    &mut played,
                    &route_id,
                    &live.replies,
                    asked["id"].clone(),
                )
                .await;
            };
            tokio::join!(suppressed_ctx.intercept(paused, false), handler_and_cdp);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }

        drop((armed, suppressed_ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
}

/// Runtime person approval of an unlisted navigation domain updates
/// `SourceDomains` and triggers `on_source_changed` so `page_sessions.source`
/// is re-sealed and survives `run.pause` + `run.resume` (#4784).
#[test]
fn runtime_approved_source_domain_triggers_source_persistence() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-source-domain".to_owned());
        let cell = watch::Sender::new(page_id.clone());
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);

        let bounds = Arc::new(
            crate::approvals::SourceDomains::for_navigation(
                &goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
                    url: "ws://127.0.0.1:9222/devtools/browser".to_owned(),
                    domains: Some(vec!["initial.example".to_owned()]),
                    headers: None,
                    exclusive: None,
                },
                true,
            )
            .expect("cdp_url with domains produces bounds"),
        );
        let approvals = crate::approvals::Approvals::default();
        let persisted_snapshots = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let persisted_ref = Arc::clone(&persisted_snapshots);
        let bounds_ref = Arc::clone(&bounds);
        let on_source_changed: crate::interception::OnSourceChanged = Arc::new(move || {
            let persisted_ref = Arc::clone(&persisted_ref);
            let bounds_ref = Arc::clone(&bounds_ref);
            Box::pin(async move {
                lock(&persisted_ref).push(bounds_ref.allowed_list());
            })
        });

        let ctx = page_context(&live, &driver, &events, cell.subscribe(), None)
            .with_source_domains(
                goodfetch_protocol::page::SessionId("session-1".to_owned()),
                Some(Arc::clone(&bounds)),
                Some((approvals.clone(), Arc::clone(&live.run), "model".to_owned())),
                Some(on_source_changed),
            );

        let run_case = async {
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_subresource_params(
                    "req-unlisted-nav",
                    "net-unlisted-nav",
                    "https://approved.example/home",
                    "Document",
                ),
            )
            .await;

            let intercept_done = tokio::sync::Notify::new();
            let intercept_fut = async {
                ctx.intercept(paused, false).await;
                intercept_done.notify_one();
            };
            let approve_and_ack = async {
                loop {
                    if let Some(answered) = approvals.answer_for_page(
                        &page_id,
                        goodfetch_protocol::page::pause::PauseAnswer::Done,
                        "reviewer".to_owned(),
                        None,
                    ) {
                        assert!(answered.accepted, "approval must be accepted");
                        break;
                    }
                    tokio::select! {
                        biased;
                        () = intercept_done.notified() => {
                            panic!("ctx.intercept returned without requesting source-domain approval");
                        }
                        () = tokio::task::yield_now() => {}
                    }
                }
                ack_command(&mut played, "Fetch.continueRequest").await;
            };
            tokio::join!(intercept_fut, approve_and_ack);
        };

        let timed = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            async {
                tokio::select! {
                    biased;
                    () = run_case => {}
                    () = &mut engine => panic!("the engine ended before the test"),
                    () = &mut connection => panic!("the page's connection ended before the test"),
                }
            },
        ))
        .await;
        assert!(timed.is_ok(), "source-domain approval test timed out");

        assert!(
            bounds.check_url("https://approved.example/home").is_ok(),
            "approved domain must be allowed in memory"
        );
        let snapshots = lock(&persisted_snapshots).clone();
        assert_eq!(
            snapshots.len(),
            1,
            "approving an unlisted domain must invoke on_source_changed once: {snapshots:?}"
        );
        assert!(
            snapshots[0].contains(&"approved.example".to_owned()),
            "on_source_changed must see the newly approved domain: {snapshots:?}"
        );

        drop((ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
}

/// During Response recording replay, `verify_charset_body` must never issue a
/// live charset verification GET (`C5.charset_refetches == 0`, #4915).
#[test]
fn verify_charset_body_skips_live_refetch_during_replay() {
    use crate::sync::Ordering;
    use std::pin::Pin;

    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_cache::ResponseSource;
    use goodfetch_engine::response_recording::Replayed;

    use crate::interception::{CharsetExpected, CharsetRefetch, CharsetVerification};

    struct CountingRefetch(Arc<AtomicUsize>);

    impl CharsetRefetch for CountingRefetch {
        fn verify<'a>(
            &'a self,
            _expected: CharsetExpected<'a>,
            _steps: &'a EngineRequests,
            _nav: crate::cdp::driver::NavigationGuard,
        ) -> Pin<Box<dyn std::future::Future<Output = CharsetVerification> + Send + 'a>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { CharsetVerification::Whole })
        }
    }

    let refetch_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&refetch_calls);

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-replay-charset".to_owned());
        let cell = watch::Sender::new(page_id.clone());
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);

        let replayed = Arc::new(Replayed::empty(Masks::new()));
        let caching = Caching::of(
            ResponseSource::default().recording(replayed),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        );
        let ctx = page_context_with_options(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            caching,
            false,
            Refusals::default(),
            Some(Arc::new(CountingRefetch(calls_ref))),
        );
        let run_case = async {
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "fetch-replay-chunked",
                    "net-replay-chunked",
                    replay::FRAME,
                    "https://site.test/chunked-utf8",
                    200,
                    &[
                        ("Content-Type", "text/html"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ),
            )
            .await;
            let headers = paused.response_header_list();
            assert!(
                matches!(
                    ctx.verify_charset_body(&paused, 200, &headers, b"0123456789ab", None)
                        .await,
                    super::CharsetBodyCheck::Whole
                ),
                "replay must accept recorded response without issuing a live charset refetch"
            );
        };
        let timed = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            async {
                tokio::select! {
                    biased;
                    () = run_case => {}
                    () = &mut engine => panic!("the engine ended before the test"),
                    () = &mut connection => panic!("the page's connection ended before the test"),
                }
            },
        ))
        .await;
        assert!(timed.is_ok(), "replay charset test timed out");
        drop((ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
    assert_eq!(
        refetch_calls.load(Ordering::SeqCst),
        0,
        "verify_charset_body must never issue a live GET during replay"
    );
}

/// In `mode: "record"`, `read_document` records whole responses and records
/// both `CharsetCompleteness::Cut` and `CharsetVerification::Cut` with
/// `truncated = true` while storing zero Response cache entries for cuts (#4915).
#[test]
fn read_document_records_whole_and_charset_cut_responses_without_caching_cuts() {
    use goodfetch_engine::response_cache::{CacheRequest, Capture, Capturing, ResponseSource};

    use crate::interception::{CharsetExpected, CharsetRefetch, CharsetVerification};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedEntry {
        url: String,
        truncated: bool,
        body: Vec<u8>,
        content_length: Option<String>,
    }

    #[derive(Debug, Default)]
    struct RecordedList(Mutex<Vec<RecordedEntry>>);

    impl Capture for RecordedList {
        fn capture(
            &self,
            request: CacheRequest,
            head: ResponseHead,
            body: Bytes,
            truncated: bool,
            _recorded_at: std::time::SystemTime,
        ) -> Capturing<'_> {
            let content_length = head
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.clone());
            lock(&self.0).push(RecordedEntry {
                url: request.url,
                truncated,
                body: body.to_vec(),
                content_length,
            });
            Box::pin(async { 1_u64 })
        }

        fn mark_truncated(&self, _sequence: u64) {}
    }

    struct CutRefetch;

    impl CharsetRefetch for CutRefetch {
        fn verify<'a>(
            &'a self,
            _expected: CharsetExpected<'a>,
            _steps: &'a EngineRequests,
            _nav: crate::cdp::driver::NavigationGuard,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CharsetVerification> + Send + 'a>>
        {
            Box::pin(async {
                CharsetVerification::Cut {
                    received: 4,
                    expected: None,
                }
            })
        }
    }

    let captured = Arc::new(RecordedList::default());
    let captured_ref = Arc::clone(&captured);

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-record-doc".to_owned());
        let cell = watch::Sender::new(page_id.clone());
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);

        let caching = Caching::of(
            ResponseSource::default().capturing(Arc::clone(&captured_ref) as Arc<dyn Capture>),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        );
        let ctx = page_context_with_options(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            caching,
            false,
            Refusals::default(),
            Some(Arc::new(CutRefetch)),
        );
        let make_storing = |url: &str, paused: &PausedRequest| Storing {
            network_id: paused.network_id().cloned(),
            request: CacheRequest::new("GET", &url.parse().unwrap(), &[], Bytes::new()),
            kept_out: None,
            stale: None,
            navigation: true,
            scope: EntryScope::default(),
            no_cache_store: false,
        };

        let run_case = async {
            // 1. CharsetCompleteness::Cut (short Content-Length) -> fails & records truncated=true, 0 cache entry.
            let charset_reader = Reader::new(ScriptedReader {
                after_body: Reading::Charset("utf-8".to_owned()),
            });
            let short_url = "https://site.test/short-charset";
            let short_paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-short",
                    "n-short",
                    replay::FRAME,
                    short_url,
                    200,
                    &[("Content-Type", "text/html"), ("Content-Length", "500")],
                ),
            )
            .await;
            tokio::join!(
                ctx.read_document(
                    &charset_reader,
                    &short_paused,
                    200,
                    false,
                    Some(make_storing(short_url, &short_paused)),
                    None,
                ),
                reply_body_and_next(&mut played, "Fetch.failRequest", Some(b"half")),
            );
            assert!(
                lock(&ctx.state.pending_cache).is_none(),
                "CharsetCompleteness::Cut must never stage a Response cache entry"
            );

            // 2. CharsetVerification::Cut (chunked + refetch cut) -> fails & records truncated=true, 0 cache entry.
            let verify_url = "https://site.test/verify-cut";
            let verify_paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-vcut",
                    "n-vcut",
                    replay::FRAME,
                    verify_url,
                    200,
                    &[
                        ("Content-Type", "text/html"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ),
            )
            .await;
            tokio::join!(
                ctx.read_document(
                    &charset_reader,
                    &verify_paused,
                    200,
                    false,
                    Some(make_storing(verify_url, &verify_paused)),
                    None,
                ),
                reply_body_and_next(&mut played, "Fetch.failRequest", Some(b"part")),
            );
            assert!(
                lock(&ctx.state.pending_cache).is_none(),
                "CharsetVerification::Cut must never stage a Response cache entry"
            );

            // 3. Whole Charset document (Content-Length matches) -> fulfills & records truncated=false.
            let whole_url = "https://site.test/whole-charset";
            let whole_paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-whole",
                    "n-whole",
                    replay::FRAME,
                    whole_url,
                    200,
                    &[("Content-Type", "text/html"), ("Content-Length", "5")],
                ),
            )
            .await;
            tokio::join!(
                ctx.read_document(
                    &charset_reader,
                    &whole_paused,
                    200,
                    false,
                    Some(make_storing(whole_url, &whole_paused)),
                    None,
                ),
                reply_body_and_next(&mut played, "Fetch.fulfillRequest", Some(b"hello")),
            );

            // 4. Whole AsItCame document -> continues via stored_or_sent_on with 1 body read & records truncated=false.
            let as_it_came_reader = Reader::new(ScriptedReader {
                after_body: Reading::AsItCame,
            });
            let as_it_came_url = "https://site.test/as-it-came";
            let as_it_came_paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-as-came",
                    "n-as-came",
                    replay::FRAME,
                    as_it_came_url,
                    200,
                    &[("Content-Type", "text/html"), ("Content-Length", "2")],
                ),
            )
            .await;
            tokio::join!(
                ctx.read_document(
                    &as_it_came_reader,
                    &as_it_came_paused,
                    200,
                    false,
                    Some(make_storing(as_it_came_url, &as_it_came_paused)),
                    None,
                ),
                reply_body_and_next(&mut played, "Fetch.continueResponse", Some(b"ok")),
            );
        };

        let timed = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            async {
                tokio::select! {
                    biased;
                    () = run_case => {}
                    () = &mut engine => panic!("the engine ended before the test"),
                    () = &mut connection => panic!("the page's connection ended before the test"),
                }
            },
        ))
        .await;
        assert!(timed.is_ok(), "record document test timed out");

        drop((ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });

    assert_eq!(
        lock(&captured.0).clone(),
        vec![
            RecordedEntry {
                url: "https://site.test/short-charset".to_owned(),
                truncated: true,
                body: b"half".to_vec(),
                content_length: Some("500".to_owned()),
            },
            RecordedEntry {
                url: "https://site.test/verify-cut".to_owned(),
                truncated: true,
                body: b"part".to_vec(),
                content_length: None,
            },
            RecordedEntry {
                url: "https://site.test/whole-charset".to_owned(),
                truncated: false,
                body: b"hello".to_vec(),
                content_length: None,
            },
            RecordedEntry {
                url: "https://site.test/as-it-came".to_owned(),
                truncated: false,
                body: b"ok".to_vec(),
                content_length: None,
            },
        ]
    );
}

/// When `CharsetRefetch::verify` fails (mismatch, 429, denied permit, proxy
/// store failure, or cancellation), `read_document` forwards the exact
/// `CharsetExpected { url, status, body }` and fails the navigation without
/// fulfilling, caching, or recording the response (#4914).
#[test]
fn verify_charset_body_passes_expected_and_withholds_fulfill_cache_and_recording_on_failure() {
    use goodfetch_engine::response_cache::{CacheRequest, Capture, Capturing, ResponseSource};
    use goodfetch_protocol::page::{NAVIGATION_FAILED, NavigationFailedDetails};

    use crate::interception::{CharsetExpected, CharsetRefetch, CharsetVerification};

    #[derive(Debug, Default)]
    struct SeenExpected {
        calls: Mutex<Vec<(String, u16, Vec<u8>)>>,
    }

    impl CharsetRefetch for SeenExpected {
        fn verify<'a>(
            &'a self,
            expected: CharsetExpected<'a>,
            _steps: &'a EngineRequests,
            _nav: crate::cdp::driver::NavigationGuard,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CharsetVerification> + Send + 'a>>
        {
            lock(&self.calls).push((
                expected.url.to_owned(),
                expected.status,
                expected.body.to_vec(),
            ));
            let error = CallError::new(
                &NAVIGATION_FAILED,
                "charset verification body mismatch",
                &NavigationFailedDetails {
                    url: Some(expected.url.to_owned()),
                    error: Some("charset_verification_body_mismatch".to_owned()),
                },
            );
            Box::pin(async move { CharsetVerification::Failed(error) })
        }
    }

    #[derive(Debug, Default)]
    struct RecordingSpy(Mutex<Vec<String>>);

    impl Capture for RecordingSpy {
        fn capture(
            &self,
            request: CacheRequest,
            _head: ResponseHead,
            _body: Bytes,
            _truncated: bool,
            _recorded_at: std::time::SystemTime,
        ) -> Capturing<'_> {
            lock(&self.0).push(request.url);
            Box::pin(async { 1_u64 })
        }

        fn mark_truncated(&self, _sequence: u64) {}
    }

    let seen = Arc::new(SeenExpected::default());
    let seen_ref = Arc::clone(&seen);
    let recorded = Arc::new(RecordingSpy::default());
    let recorded_ref = Arc::clone(&recorded);
    let mut left_error: Option<CallError> = None;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-charset-fail".to_owned());
        let cell = watch::Sender::new(page_id.clone());
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);

        let caching = Caching::of(
            ResponseSource::default().capturing(Arc::clone(&recorded_ref) as Arc<dyn Capture>),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        );
        let ctx = page_context_with_options(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            caching,
            false,
            Refusals::default(),
            Some(Arc::clone(&seen_ref) as Arc<dyn CharsetRefetch>),
        );
        let charset_reader = Reader::new(ScriptedReader {
            after_body: Reading::Charset("utf-8".to_owned()),
        });
        let target_url = "https://site.test/mismatch-charset";
        let storing = |paused: &PausedRequest| Storing {
            network_id: paused.network_id().cloned(),
            request: CacheRequest::new("GET", &target_url.parse().unwrap(), &[], Bytes::new()),
            kept_out: None,
            stale: None,
            navigation: true,
            scope: EntryScope::default(),
            no_cache_store: false,
        };

        let run_case = async {
            let _waiting = driver.navigation_waiting(None);
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-mismatch",
                    "n-mismatch",
                    replay::FRAME,
                    target_url,
                    200,
                    &[
                        ("Content-Type", "text/html"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ),
            )
            .await;
            tokio::join!(
                ctx.read_document(
                    &charset_reader,
                    &paused,
                    200,
                    false,
                    Some(storing(&paused)),
                    None,
                ),
                reply_body_and_next(&mut played, "Fetch.failRequest", Some("café".as_bytes())),
            );
            assert!(
                lock(&ctx.state.pending_cache).is_none(),
                "CharsetVerification::Failed must never stage a Response cache entry"
            );
            left_error = lock(&ctx.state.failure).take();
        };

        let timed = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            async {
                tokio::select! {
                    biased;
                    () = run_case => {}
                    () = &mut engine => panic!("the engine ended before the test"),
                    () = &mut connection => panic!("the page's connection ended before the test"),
                }
            },
        ))
        .await;
        assert!(timed.is_ok(), "charset verification failure test timed out");

        drop((ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });

    assert_eq!(
        lock(&seen.calls).clone(),
        vec![(
            "https://site.test/mismatch-charset".to_owned(),
            200,
            "café".as_bytes().to_vec(),
        )]
    );
    assert!(
        lock(&recorded.0).is_empty(),
        "CharsetVerification::Failed must not write a recording entry"
    );
    let error = left_error.expect("left failure for waiting navigation");
    assert_eq!(error.code(), NAVIGATION_FAILED.name);
    assert_eq!(
        error
            .details()
            .and_then(|d| d.get("error"))
            .and_then(|v| v.as_str()),
        Some("charset_verification_body_mismatch")
    );
}

/// Request-stage `NavigationGuard` capture is preserved across redirects of the
/// same `NetworkId` and aborts charset verification before invoking
/// `CharsetRefetch::verify` whenever the originating `page.goto` ends (timeout
/// or cancellation) or is superseded by a newer `page.goto`, leaving zero
/// verification calls, zero `state.leave` poisoning, and zero refusal/recording
/// writes (#4914).
#[test]
fn request_stage_navigation_guard_aborts_abandoned_and_superseded_charset_verification() {
    use crate::interception::{CharsetExpected, CharsetRefetch, CharsetVerification};

    struct CountingRefetch(AtomicUsize);

    impl CharsetRefetch for CountingRefetch {
        fn verify<'a>(
            &'a self,
            _expected: CharsetExpected<'a>,
            _steps: &'a EngineRequests,
            _nav: crate::cdp::driver::NavigationGuard,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CharsetVerification> + Send + 'a>>
        {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { CharsetVerification::Whole })
        }
    }

    let refetch_calls = Arc::new(CountingRefetch(AtomicUsize::new(0)));
    let refetch_ref = Arc::clone(&refetch_calls);
    let mut left_after_abandoned: Option<CallError> = None;
    let mut left_after_superseded: Option<CallError> = None;
    let mut fail_reasons = Vec::new();

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let charset_reader = Reader::new(ScriptedReader {
            after_body: Reading::Charset("utf-8".to_owned()),
        });
        let driver = driver.with_reader(Some(charset_reader));
        let page_id = PageId("page-nav-guard".to_owned());
        let cell = watch::Sender::new(page_id.clone());
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let ctx = page_context_with_options(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            Caching::of(
                goodfetch_engine::response_cache::ResponseSource::default(),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            ),
            false,
            Refusals::default(),
            Some(Arc::clone(&refetch_ref) as Arc<dyn CharsetRefetch>),
        );

        let run_case = async {
            // 1. Capture Request-stage guard on hop 1, preserve across 302 redirect on
            //    the same NetworkId, drop NavigationCall before final response arrives.
            let _superseded_1 = driver.navigation_started();
            let waiting_1 = driver.navigation_waiting(None);
            let hop1_req = send_paused(
                &cdp,
                &mut played,
                paused_request_params("f-r1", "n-redir", "https://site.test/hop1"),
            )
            .await;
            tokio::join!(ctx.intercept(hop1_req, false), async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Fetch.continueRequest");
                played.send(&[replay::answer(&cmd, json!({}))]).await;
            });

            // 302 redirect response keeps the NavigationGuard keyed by `n-redir`.
            let hop1_resp = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-r1",
                    "n-redir",
                    replay::FRAME,
                    "https://site.test/hop1",
                    302,
                    &[("Location", "https://site.test/hop2")],
                ),
            )
            .await;
            tokio::join!(ctx.responded(&hop1_resp), async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Fetch.continueResponse");
                played.send(&[replay::answer(&cmd, json!({}))]).await;
            });

            // Drop `waiting_1` BEFORE hop 2's request & response complete: hop 2 must
            // preserve hop 1's captured guard (not overwrite it with `captured = None`).
            drop(waiting_1);

            let hop2_req = send_paused(
                &cdp,
                &mut played,
                json!({
                    "requestId": "f-r2",
                    "networkId": "n-redir",
                    "redirectedRequestId": "f-r1",
                    "frameId": replay::FRAME,
                    "resourceType": "Document",
                    "request": {
                        "url": "https://site.test/hop2",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                }),
            )
            .await;
            tokio::join!(ctx.intercept(hop2_req, false), async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Fetch.continueRequest");
                played.send(&[replay::answer(&cmd, json!({}))]).await;
            });

            let hop2_resp = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-r2",
                    "n-redir",
                    replay::FRAME,
                    "https://site.test/hop2",
                    200,
                    &[
                        ("Content-Type", "text/html"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ),
            )
            .await;
            let ((), reason_1) = tokio::join!(ctx.responded(&hop2_resp), async {
                let body_cmd = played.command().await;
                assert_eq!(body_cmd["method"], "Fetch.getResponseBody");
                played
                    .send(&[replay::answer(
                        &body_cmd,
                        json!({
                            "body": BASE64.encode("café".as_bytes()),
                            "base64Encoded": true,
                        }),
                    )])
                    .await;
                let fail_cmd = played.command().await;
                assert_eq!(fail_cmd["method"], "Fetch.failRequest");
                let reason = fail_cmd["params"]["errorReason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                played.send(&[replay::answer(&fail_cmd, json!({}))]).await;
                reason
            });
            fail_reasons.push(reason_1);
            left_after_abandoned = lock(&ctx.state.failure).take();

            // 2. Originating navigation superseded by a NEW `page.goto` while GET #1 is in
            //    flight: late response must abort without poisoning the new waiting call.
            let _superseded_2 = driver.navigation_started();
            let waiting_2 = driver.navigation_waiting(None);
            let old_req = send_paused(
                &cdp,
                &mut played,
                paused_request_params("f-old", "n-old", "https://site.test/old"),
            )
            .await;
            tokio::join!(ctx.intercept(old_req, false), async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], "Fetch.continueRequest");
                played.send(&[replay::answer(&cmd, json!({}))]).await;
            });

            drop(waiting_2);
            let _superseded_3 = driver.navigation_started();
            let _waiting_3 = driver.navigation_waiting(None);

            let old_resp = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-old",
                    "n-old",
                    replay::FRAME,
                    "https://site.test/old",
                    200,
                    &[
                        ("Content-Type", "text/html"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ),
            )
            .await;
            let ((), reason_2) = tokio::join!(ctx.responded(&old_resp), async {
                let body_cmd = played.command().await;
                assert_eq!(body_cmd["method"], "Fetch.getResponseBody");
                played
                    .send(&[replay::answer(
                        &body_cmd,
                        json!({
                            "body": BASE64.encode("café".as_bytes()),
                            "base64Encoded": true,
                        }),
                    )])
                    .await;
                let fail_cmd = played.command().await;
                assert_eq!(fail_cmd["method"], "Fetch.failRequest");
                let reason = fail_cmd["params"]["errorReason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                played.send(&[replay::answer(&fail_cmd, json!({}))]).await;
                reason
            });
            fail_reasons.push(reason_2);
            left_after_superseded = lock(&ctx.state.failure).take();
        };

        let timed = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            async {
                tokio::select! {
                    biased;
                    () = run_case => {}
                    () = &mut engine => panic!("the engine ended before the test"),
                    () = &mut connection => panic!("the page's connection ended before the test"),
                }
            },
        ))
        .await;
        assert!(timed.is_ok(), "navigation guard pipeline test timed out");

        drop((ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });

    assert_eq!(
        refetch_calls.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "abandoned and superseded navigations must never invoke CharsetRefetch::verify"
    );
    assert_eq!(fail_reasons, vec!["Aborted", "Aborted"]);
    assert!(
        left_after_abandoned.is_none(),
        "abandoned late response must leave no state failure"
    );
    assert!(
        left_after_superseded.is_none(),
        "superseded late response must not poison the new waiting navigation"
    );
}

/// Helper building a `RunPoliteness` backed by a dedicated `SharedPoliteness`
/// whose SQLite path and `TaskOwner` the test controls directly, so tests can
/// trigger store-open failures and mid-redirect permit-take failures without
/// cancelling the Run itself (#4904).
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture uses deterministic Entropy::seeded (ADR 0059)"
)]
fn test_run_politeness(
    env: &TestEnv,
    live: &LiveRun,
    path: std::path::PathBuf,
    store_owner: &Arc<goodfetch_engine::tasks::TaskOwner>,
    vfs: Option<String>,
    storage_failed: Option<Arc<AtomicBool>>,
) -> goodfetch_engine::politeness::RunPoliteness {
    use goodfetch_engine::politeness::{
        PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };

    let home = goodfetch_engine::home::Home::new(env.home().to_path_buf());
    let secrets = goodfetch_engine::secrets::Secrets::new(
        goodfetch_engine::secrets::Carried {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: home.clone(),
            entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
        },
        Arc::new(goodfetch_engine::audit::AuditLog::of(
            &home,
            None,
            Arc::clone(store_owner),
        )),
        Arc::clone(store_owner),
        live.run.identity.clock(),
    );
    let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path,
        options: PolitenessOptions {
            vfs,
            ..PolitenessOptions::default()
        },
        tables: vec![crate::proxy::TABLES],
        holder_gone: |_, _| false,
        engine: "test-pipeline".to_owned(),
        clock: live.run.identity.clock(),
        secrets,
        owner: store_owner.part("Politeness store"),
    }));
    let watch_owner = Arc::clone(store_owner);
    let on_storage_failures: goodfetch_engine::politeness::OnStorageFailures =
        Box::new(move |mut rx, _| {
            if let Some(flag) = &storage_failed {
                let flag = Arc::clone(flag);
                let token = watch_owner.child_token();
                watch_owner.spawn(async move {
                    tokio::select! {
                        () = token.cancelled() => {}
                        res = rx.wait_for(Option::is_some) => {
                            if res.is_ok() {
                                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                    }
                });
            }
        });
    RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: live.run.identity.id().to_string(),
        epoch: 1,
        folder: live.run.identity.folder().to_owned(),
        admits: false,
        on_storage_failures,
        on_store_degraded: None,
        owner: live.run.identity.owner().state_owner(),
    })
}

/// Resolves Run-layer settings for Collie proxy tests.
fn proxy_test_settings(run: Value) -> goodfetch_engine::settings::Resolved {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;

    let Value::Object(map) = run else {
        unreachable!("settings object");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap(),
        ..Layers::default()
    };
    resolve(&layers, Product::Collie, Product::Collie).unwrap()
}

/// Expects the next CDP command on `played` to be `Fetch.failRequest` with the
/// given `errorReason` and answers it cleanly.
async fn expect_fail_request(played: &mut Played, expected_reason: &str) {
    let command = played.command().await;
    assert_eq!(command["method"], "Fetch.failRequest", "{command}");
    assert_eq!(
        command["params"]["errorReason"], expected_reason,
        "{command}"
    );
    assert!(played.send(&[answer(&command, json!({}))]).await);
}

fn paused_redirect_params(req_id: &str, net_id: &str, target: &str, from: &str) -> Value {
    json!({
        "requestId": req_id,
        "networkId": net_id,
        "frameId": replay::FRAME,
        "resourceType": "Document",
        "redirectedRequestId": from,
        "request": {
            "url": target,
            "method": "GET",
            "headers": {},
            "initialPriority": "VeryHigh",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
    })
}

/// Counts `goodfetch::run::outcome` trace lines emitted for `error_code`.
fn count_recorded_outcomes(
    captured: &goodfetch_test_support::CapturedLog,
    error_code: &str,
) -> usize {
    String::from_utf8_lossy(&captured.written())
        .lines()
        .filter(|line| line.contains(error_code))
        .count()
}

/// Collie navigation interception withholds proxied hops unsent on store-open
/// failure — both on an initial proxied request and after a permitted redirect
/// from a `proxy.bypass` direct route — while the bypassed direct hop succeeds,
/// zero proxied `Fetch.continueRequest` commands leave, Run outcome counting
/// records each withheld `!waiting` hop exactly once (never double-counted),
/// and the error is `run_state_unavailable`, never `proxy_unavailable` or
/// `blocked` (#4904).
#[test]
fn proxy_permit_store_open_failure_withholds_initial_and_redirect_hops_unsent() {
    use goodfetch_engine::runs::outcome::OUTCOME_TARGET;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;

    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    let (subscriber, captured) =
        goodfetch_test_support::capturing_with_exercise(&[(OUTCOME_TARGET, tracing::Level::TRACE)]);
    tracing::subscriber::with_default(subscriber, || {
        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = LiveRun::start(&env).await;
            // Point SharedPoliteness at an existing directory so SQLite open fails deterministically.
            let broken_path = env.home().to_path_buf();
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let politeness =
                test_run_politeness(&env, &live, broken_path, &store_owner, None, None);
            let powers = ProxyRunPowers {
                identity: live.run.identity.clone(),
                secrets: live.run.keys.secrets().clone(),
                politeness,
                charging: live.run.charging.clone(),
                refusals: live.run.engine.refusals(),
                plugins: Arc::clone(&live.run.plugins),
            };
            let settings = proxy_test_settings(json!({
                "proxy": { "server": "http://127.0.0.1:3128", "bypass": "direct.test" },
                "politeness": { "proxy": { "concurrency": 1 } },
            }));
            let proxy = Arc::new(
                SessionProxy::open(
                    &settings,
                    &powers,
                    &Opening {
                        session: &SessionId("s-open-fail".to_owned()),
                        ordinal: 1,
                        currencies: &[],
                        proxy_kind: None,
                    },
                )
                .await
                .unwrap()
                .expect("SessionProxy opens with OpenFailed"),
            );

            let (gate, site_permits_issued, site_permits_live) = CountingPermitGate::new();
            let (driver, mut played, mut connection) = played_page();
            let driver = driver.with_proxy(proxy).with_value(
                PageValue::new(gate, AlwaysHoldLease),
                live.run.identity.clock(),
            );
            let cell = watch::Sender::new(PageId("page-1".to_owned()));
            let refusals = Refusals::default();
            let events = PageEvents::start(
                cell.subscribe(),
                driver.clone(),
                crate::sessions::events_run(&live.run),
                live.events.clone(),
                refusals.clone(),
                goodfetch_engine::deadline::Deadline::of_resolved(
                    live.run
                        .identity
                        .settings()
                        .map(goodfetch_engine::settings::RunSettings::resolved),
                    &goodfetch_protocol::settings::TIMEOUT_WAIT,
                ),
                PageEventsOptions::default(),
            );
            let mut failed_events = events.listen(PageEventName::RequestFailed, false);
            let context = page_context_with_favicon(
                &live,
                &driver,
                &events,
                cell.subscribe(),
                None,
                false,
                refusals,
            );
            let cdp = CdpPage::of(&driver);

            let run_case = async {
                // 1. Initial proxied hop -> withheld unsent with Fetch.failRequest(Failed).
                let req1 = send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("req-init", "net-init", "http://proxied.test/start"),
                )
                .await;
                tokio::join!(
                    context.intercept(req1, false),
                    expect_fail_request(&mut played, "Failed"),
                );
                assert!(
                    played
                        .send(&network_failed_events(
                            "net-init",
                            "http://proxied.test/start",
                            "http://proxied.test/start",
                        ))
                        .await
                );
                let initial_failed = failed_events
                    .heard()
                    .await
                    .expect("withheld initial hop must emit RequestFailed");
                assert_eq!(
                    initial_failed["failure"]["error"]["code"],
                    RUN_STATE_UNAVAILABLE.name
                );
                assert_eq!(
                    count_recorded_outcomes(&captured, RUN_STATE_UNAVAILABLE.name),
                    1,
                    "withheld !waiting initial hop must record Run outcome exactly once"
                );
                assert_eq!(
                    site_permits_issued.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "site gate must have issued a permit for the initial hop"
                );
                assert_eq!(
                    site_permits_live.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "site gate permit must be released when proxy permit fails"
                );

                // 2. Policy-authorized direct route (`proxy.bypass`) -> allowed & continued.
                let req_direct = send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("req-direct", "net-redir", "http://direct.test/start"),
                )
                .await;
                tokio::join!(
                    context.intercept(req_direct, false),
                    ack_command(&mut played, "Fetch.continueRequest"),
                );

                // 3. Permitted redirect from bypassed direct hop to proxied host -> withheld unsent!
                let req_redirect = send_paused(
                    &cdp,
                    &mut played,
                    paused_redirect_params(
                        "req-redir-2",
                        "net-redir",
                        "http://proxied.test/after",
                        "req-direct",
                    ),
                )
                .await;
                tokio::join!(
                    context.intercept(req_redirect, false),
                    expect_fail_request(&mut played, "Failed"),
                );
                assert!(
                    played
                        .send(&network_failed_events(
                            "net-redir",
                            "http://direct.test/start",
                            "http://proxied.test/after",
                        ))
                        .await
                );
                let redirect_failed = failed_events
                    .heard()
                    .await
                    .expect("withheld redirect hop must emit RequestFailed");
                assert_eq!(
                    redirect_failed["failure"]["error"]["code"],
                    RUN_STATE_UNAVAILABLE.name
                );
                assert_eq!(
                    count_recorded_outcomes(&captured, RUN_STATE_UNAVAILABLE.name),
                    2,
                    "withheld !waiting redirect hop must record Run outcome exactly once more"
                );
                assert_eq!(
                    site_permits_issued.load(std::sync::atomic::Ordering::SeqCst),
                    3,
                    "site gate must have issued permits for initial, direct, and redirect hops"
                );
                assert_eq!(
                    site_permits_live.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "site gate permit must be released when redirect proxy permit fails"
                );
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
                () = &mut connection => panic!("connection ended before test"),
            }
            store_owner.stop().await;
            drop((context, cdp, events, driver, played, live));
            tokio::join!(engine, connection);
        });
    });
}

/// Collie navigation interception withholds proxied hops unsent on permit-take
/// failure — separately on an initial proxied hop and after a permitted
/// proxied redirect — and contrasts ordinary grant vs cancellation (#4904).
#[test]
fn proxy_permit_take_failure_and_cancellation_contrast_ordinary_grant() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::CALL_CANCELLED;
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;

    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let politeness_path = env.home().join("politeness-take-fail.sqlite");
        let vfs = goodfetch_test_support::CrashVfs::register(
            &env.unique_name("collie-proxy-take-fail"),
            env.seed(),
        )
        .unwrap();
        let storage_failed = Arc::new(AtomicBool::new(false));
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let session_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let politeness = test_run_politeness(
            &env,
            &live,
            politeness_path,
            &store_owner,
            Some(vfs.name().to_owned()),
            Some(Arc::clone(&storage_failed)),
        );
        let powers = ProxyRunPowers {
            identity: live.run.identity.starting_on(&session_owner),
            secrets: live.run.keys.secrets().clone(),
            politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let settings = proxy_test_settings(json!({
            "proxy": { "server": "http://127.0.0.1:3128", "username": "shared-acct" },
            "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        }));
        let proxy = Arc::new(
            SessionProxy::open(
                &settings,
                &powers,
                &Opening {
                    session: &SessionId("s-take-fail".to_owned()),
                    ordinal: 1,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens cleanly"),
        );

        let (gate, site_permits_issued, site_permits_live) = CountingPermitGate::new();
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_proxy(Arc::clone(&proxy)).with_value(
            PageValue::new(gate, AlwaysHoldLease),
            live.run.identity.clock(),
        );
        let cell = watch::Sender::new(PageId("page-1".to_owned()));
        let refusals = Refusals::default();
        let events = PageEvents::start(
            cell.subscribe(),
            driver.clone(),
            crate::sessions::events_run(&live.run),
            live.events.clone(),
            refusals.clone(),
            goodfetch_engine::deadline::Deadline::of_resolved(
                live.run
                    .identity
                    .settings()
                    .map(goodfetch_engine::settings::RunSettings::resolved),
                &goodfetch_protocol::settings::TIMEOUT_WAIT,
            ),
            PageEventsOptions::default(),
        );
        let mut failed_events = events.listen(PageEventName::RequestFailed, false);
        let context = page_context_with_favicon(
            &live,
            &driver,
            &events,
            cell.subscribe(),
            None,
            false,
            refusals,
        );
        let cdp = CdpPage::of(&driver);

        let run_case = async {
            // 1. Ordinary grant on hop 1 -> continued with proxy Permit held.
            let hop1 = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-1", "net-1", "http://proxied.test/start"),
            )
            .await;
            tokio::join!(
                context.intercept(hop1, false),
                ack_command(&mut played, "Fetch.continueRequest"),
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), proxy.permit())
                    .await
                    .is_err(),
                "hop 1 must hold the concurrency: 1 proxy permit"
            );

            // 2. Ordinary grant on permitted redirect hop 2 -> previous Permit released,
            //    new Permit taken, continued cleanly.
            let hop2 = send_paused(
                &cdp,
                &mut played,
                paused_redirect_params("req-2", "net-1", "http://proxied.test/hop2", "req-1"),
            )
            .await;
            tokio::join!(
                context.intercept(hop2, false),
                ack_command(&mut played, "Fetch.continueRequest"),
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), proxy.permit())
                    .await
                    .is_err(),
                "redirect hop 2 must hold the concurrency: 1 proxy permit"
            );

            // 3. Permit-take failure after permitted redirect: inject a real SQLite
            //    storage fault (`IoFault::Full`) before hop 3 arrives -> hop 3 is
            //    withheld unsent with `run_state_unavailable` and essential storage
            //    failure watching still fires.
            vfs.fail_at(vfs.operations(), goodfetch_test_support::IoFault::Full);
            let hop3 = send_paused(
                &cdp,
                &mut played,
                paused_redirect_params("req-3", "net-1", "http://proxied.test/hop3", "req-2"),
            )
            .await;
            tokio::join!(
                context.intercept(hop3, false),
                expect_fail_request(&mut played, "Failed"),
            );
            assert!(
                played
                    .send(&network_failed_events(
                        "net-1",
                        "http://proxied.test/hop2",
                        "http://proxied.test/hop3",
                    ))
                    .await
            );
            let redirect_take_failed = failed_events
                .heard()
                .await
                .expect("withheld redirect hop must emit RequestFailed");
            assert_eq!(
                redirect_take_failed["failure"]["error"]["code"],
                RUN_STATE_UNAVAILABLE.name
            );
            assert_eq!(
                site_permits_issued.load(std::sync::atomic::Ordering::SeqCst),
                3,
                "site gate must have issued permits for hops 1, 2, and 3"
            );
            assert_eq!(
                site_permits_live.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "site gate permit must be released when redirect proxy permit fails"
            );
            tokio::task::yield_now().await;
            assert!(
                storage_failed.load(std::sync::atomic::Ordering::SeqCst),
                "essential storage failure watcher must still observe Politeness storage fault"
            );

            // 4. Initial-hop permit-take failure on a fresh request -> also withheld unsent.
            vfs.fail_at(vfs.operations(), goodfetch_test_support::IoFault::Full);
            let hop_init = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-4", "net-4", "http://proxied.test/initial-fail"),
            )
            .await;
            tokio::join!(
                context.intercept(hop_init, false),
                expect_fail_request(&mut played, "Failed"),
            );
            assert!(
                played
                    .send(&network_failed_events(
                        "net-4",
                        "http://proxied.test/initial-fail",
                        "http://proxied.test/initial-fail",
                    ))
                    .await
            );
            let initial_take_failed = failed_events
                .heard()
                .await
                .expect("withheld initial hop must emit RequestFailed");
            assert_eq!(
                initial_take_failed["failure"]["error"]["code"],
                RUN_STATE_UNAVAILABLE.name
            );
            assert_eq!(
                site_permits_issued.load(std::sync::atomic::Ordering::SeqCst),
                4,
                "site gate must have issued a permit for the fresh initial hop"
            );
            assert_eq!(
                site_permits_live.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "site gate permit must be released when initial proxy permit fails"
            );

            // 5. Contrast cancellation: cancelling the Session's owner produces `call_cancelled`,
            //    never `run_state_unavailable` or `proxy_unavailable`.
            session_owner.cancel();
            let err = proxy.permit().await.unwrap_err();
            assert_eq!(err.code(), CALL_CANCELLED.name);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        store_owner.stop().await;
        session_owner.stop().await;
        drop((context, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
}

/// When a navigation call is waiting (`driver.navigation_waiting(None)`, as in
/// `page.goto`), a withheld mandatory proxy Permit leaves `run_state_unavailable`
/// on the page's failure slot (for `PageInterception::take_failure`) without
/// emitting a duplicate Run outcome on `Network.loadingFailed`, and cancelling
/// the Session while `intercept()` runs leaves `call_cancelled` (#4904).
#[test]
fn proxy_permit_waiting_navigation_leaves_failure_and_cancellation_through_intercept() {
    use goodfetch_engine::runs::outcome::OUTCOME_TARGET;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::CALL_CANCELLED;
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;

    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    let (subscriber, captured) =
        goodfetch_test_support::capturing_with_exercise(&[(OUTCOME_TARGET, tracing::Level::TRACE)]);
    tracing::subscriber::with_default(subscriber, || {
        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = LiveRun::start(&env).await;
            let broken_path = env.home().to_path_buf();
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let session_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let politeness =
                test_run_politeness(&env, &live, broken_path, &store_owner, None, None);
            let powers = ProxyRunPowers {
                identity: live.run.identity.starting_on(&session_owner),
                secrets: live.run.keys.secrets().clone(),
                politeness,
                charging: live.run.charging.clone(),
                refusals: live.run.engine.refusals(),
                plugins: Arc::clone(&live.run.plugins),
            };
            let settings = proxy_test_settings(json!({
                "proxy": { "server": "http://127.0.0.1:3128" },
                "politeness": { "proxy": { "concurrency": 1 } },
            }));
            let proxy = Arc::new(
                SessionProxy::open(
                    &settings,
                    &powers,
                    &Opening {
                        session: &SessionId("s-waiting".to_owned()),
                        ordinal: 1,
                        currencies: &[],
                        proxy_kind: None,
                    },
                )
                .await
                .unwrap()
                .expect("SessionProxy opens with OpenFailed"),
            );

            let (driver, mut played, mut connection) = played_page();
            let driver = driver.with_proxy(proxy);
            let cell = watch::Sender::new(PageId("page-waiting".to_owned()));
            let refusals = Refusals::default();
            let events = PageEvents::start(
                cell.subscribe(),
                driver.clone(),
                crate::sessions::events_run(&live.run),
                live.events.clone(),
                refusals.clone(),
                goodfetch_engine::deadline::Deadline::of_resolved(
                    live.run
                        .identity
                        .settings()
                        .map(goodfetch_engine::settings::RunSettings::resolved),
                    &goodfetch_protocol::settings::TIMEOUT_WAIT,
                ),
                PageEventsOptions::default(),
            );
            let mut failed_events = events.listen(PageEventName::RequestFailed, false);
            let context = page_context_with_favicon(
                &live,
                &driver,
                &events,
                cell.subscribe(),
                None,
                false,
                refusals,
            );
            let cdp = CdpPage::of(&driver);

            let run_case = async {
                // 1. Active navigation call (`waiting == true`): withheld hop leaves
                //    `run_state_unavailable` on `state.failure` (read by `take_failure`)
                //    and does not record a separate non-reply Run outcome.
                let _waiting = driver.navigation_waiting(None);
                let req1 = send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("req-w1", "net-w1", "http://proxied.test/goto"),
                )
                .await;
                tokio::join!(
                    context.intercept(req1, false),
                    expect_fail_request(&mut played, "Failed"),
                );
                let left = lock(&context.state.failure)
                    .take()
                    .expect("waiting navigation must leave failure on PageState");
                assert_eq!(left.code(), RUN_STATE_UNAVAILABLE.name);
                assert!(!left.retryable());
                assert!(
                    played
                        .send(&network_failed_events(
                            "net-w1",
                            "http://proxied.test/goto",
                            "http://proxied.test/goto",
                        ))
                        .await
                );
                let failed = failed_events
                    .heard()
                    .await
                    .expect("RequestFailed event still carries the error");
                assert_eq!(
                    failed["failure"]["error"]["code"],
                    RUN_STATE_UNAVAILABLE.name
                );
                assert_eq!(
                    count_recorded_outcomes(&captured, RUN_STATE_UNAVAILABLE.name),
                    0,
                    "waiting navigation returns error via page.goto reply, not non-reply outcome"
                );

                // 2. Cancelling the Session while `waiting == true` drives `context.intercept`
                //    to leave `call_cancelled` on `state.failure` even under OpenFailed.
                session_owner.cancel();
                let req2 = send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("req-w2", "net-w2", "http://proxied.test/cancel"),
                )
                .await;
                tokio::join!(
                    context.intercept(req2, false),
                    expect_fail_request(&mut played, "Failed"),
                );
                let cancelled = lock(&context.state.failure)
                    .take()
                    .expect("cancelled waiting navigation must leave call_cancelled");
                assert_eq!(cancelled.code(), CALL_CANCELLED.name);
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
                () = &mut connection => panic!("connection ended before test"),
            }
            store_owner.stop().await;
            session_owner.stop().await;
            drop((context, cdp, events, driver, played, live));
            tokio::join!(engine, connection);
        });
    });
}

/// A service-worker-carried navigation on a proxied Session without a site
/// navigation gate (`gate() == None`) still enters interception (`request_waits`)
/// and withholds the hop unsent with `run_state_unavailable` on the carried
/// page when mandatory proxy Permit acquisition fails (#4904).
#[test]
fn proxy_permit_service_worker_carried_navigation_withholds_without_gate() {
    use goodfetch_engine::run_trace::RequestLog;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;

    use crate::interception::navigations::{NavigatingPage, Pending};
    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let broken_path = env.home().to_path_buf();
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let politeness = test_run_politeness(&env, &live, broken_path, &store_owner, None, None);
        let powers = ProxyRunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let settings = proxy_test_settings(json!({
            "proxy": { "server": "http://127.0.0.1:3128" },
            "politeness": { "proxy": { "concurrency": 1 } },
        }));
        let proxy = Arc::new(
            SessionProxy::open(
                &settings,
                &powers,
                &Opening {
                    session: &SessionId("s-sw".to_owned()),
                    ordinal: 1,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens with OpenFailed"),
        );

        let (page_driver, page_played, mut page_conn) = played_page();
        let page_driver = page_driver.with_proxy(Arc::clone(&proxy));
        assert!(
            page_driver.value().gate().is_none(),
            "test requires gate() == None"
        );
        let (sw_driver, mut sw_played, mut sw_conn) = played_page();
        let sw_driver = sw_driver.with_proxy(Arc::clone(&proxy));
        assert!(sw_driver.value().gate().is_none());

        let page_cell = watch::Sender::new(PageId("page-sw".to_owned()));
        let page_refusals = Refusals::default();
        let page_events =
            crate::page_events::tests::started(page_cell.subscribe(), &page_driver, &live);
        let base_ctx = page_context(
            &live,
            &page_driver,
            &page_events,
            page_cell.subscribe(),
            None,
        );
        let page_state = Arc::new(PageState {
            routes: Arc::default(),
            session: Arc::clone(&base_ctx.state.session),
            own_settings: base_ctx.state.own_settings.clone(),
            failure: LeftFailure::default(),
            session_failure: Arc::clone(&base_ctx.state.session_failure),
            cosmetic: None,
            engine_requests: base_ctx.state.engine_requests.clone(),
            navigation: PendingNavigation::default(),
            navigating: Some(NavigatingPage {
                driver: page_driver.clone(),
                refusals: page_refusals,
            }),
            files: Mutex::new(None),
            own: Mutex::new(None),
            lists_on: false,
            filter_lists_off: AtomicBool::new(false),
            lists_version: None,
            scriptlets: None,
            retrying: AtomicBool::new(false),
            navigation_cache_hit: AtomicBool::new(false),
            navigation_observations: Mutex::new(std::collections::VecDeque::new()),
            lists_blocked: AtomicU64::new(0),
            lists_blocked_watermark: AtomicU64::new(0),
            document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
            has_document_list_blocks: AtomicBool::new(false),
            reset_generation: AtomicU64::new(0),
            lists_blocked_wall: AtomicU64::new(0),
            removed_fields: StaticAtomicU16::new(0),
            learned: Arc::new(Learned::default()),
            hook_blocked: Mutex::new(Vec::new()),
            has_hook_blocks: AtomicBool::new(false),
            on_document: None,
            charset_refetch: None,
            bodies: crate::page_events::PageBodies::default(),
            discovery: Mutex::new(None),
            caching: None,
            pending_cache: Mutex::new(None),
            wall_refetch: Mutex::new(None),
            set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
            blocks: Arc::new(crate::blocks::NoBlocks),
            fetch_wanted: AtomicBool::new(true),
            fetch_active: tokio::sync::OnceCell::new(),
            deferred_driver: Mutex::new(None),
            deferred_frames: Mutex::new(crate::interception::DeferredFrames {
                fetch_enabled: true,
                frames: Vec::new(),
            }),
            suppress_favicon: false,
            no_cache_store: Arc::clone(&base_ctx.state.no_cache_store),
            closed: tokio_util::sync::CancellationToken::new(),
            routed: Arc::new(watch::Sender::new(0)),
        });
        let pending = Arc::new(Pending::default());
        pending.join(&page_state);

        let sw_context = PageContext::new(
            sw_driver.clone(),
            Sender::ServiceWorker {
                session: SessionId("s-sw".to_owned()),
                log: Arc::new(RequestLog::new(&live.run.trace)),
                pending,
            },
            Arc::clone(&base_ctx.state),
            Answers::default(),
            base_ctx.policy.clone(),
            base_ctx.blocking.clone(),
            Refusals::default(),
            base_ctx.run.clone(),
        );
        let sw_cdp = CdpPage::of(&sw_driver);

        let run_case = async {
            let _waiting = page_driver.navigation_waiting(None);
            page_state.navigation.started("http://proxied.test/sw-nav");
            let paused = send_paused(
                &sw_cdp,
                &mut sw_played,
                paused_subresource_params(
                    "req-sw-1",
                    "net-sw-1",
                    "http://proxied.test/sw-nav",
                    "Other",
                ),
            )
            .await;
            assert!(
                sw_context.request_waits(&paused),
                "proxied ServiceWorker request must wait even when gate() is None"
            );
            tokio::join!(
                sw_context.intercept(paused, false),
                expect_fail_request(&mut sw_played, "Failed"),
            );
            let carried_err = lock(&page_state.failure)
                .take()
                .expect("withheld SW-carried navigation must leave failure on carried page");
            assert_eq!(carried_err.code(), RUN_STATE_UNAVAILABLE.name);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut page_conn => panic!("page connection ended before test"),
            () = &mut sw_conn => panic!("sw connection ended before test"),
        }
        store_owner.stop().await;
        drop((
            sw_context,
            base_ctx,
            sw_cdp,
            page_events,
            sw_driver,
            page_driver,
            sw_played,
            page_played,
            live,
        ));
        tokio::join!(engine, page_conn, sw_conn);
    });
}

/// If CDP rejects `Fetch.continueRequest` in `sent_on` (for example after the
/// paused navigation already vanished while waiting for a Permit), both the
/// mandatory `proxy_permit` and site `permit` are released immediately so a
/// `concurrency: 1` proxy slot is never starved (#4904).
#[test]
fn proxy_permit_sent_on_continue_request_error_releases_permits() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;

    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let politeness_path = env.home().join("politeness-sent-on-err.sqlite");
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let politeness =
            test_run_politeness(&env, &live, politeness_path, &store_owner, None, None);
        let powers = ProxyRunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let settings = proxy_test_settings(json!({
            "proxy": { "server": "http://127.0.0.1:3128", "username": "slot-check" },
            "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        }));
        let proxy = Arc::new(
            SessionProxy::open(
                &settings,
                &powers,
                &Opening {
                    session: &SessionId("s-sent-on-err".to_owned()),
                    ordinal: 1,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens cleanly"),
        );

        let (gate, site_permits_issued, site_permits_live) = CountingPermitGate::new();
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_proxy(Arc::clone(&proxy)).with_value(
            PageValue::new(gate, AlwaysHoldLease),
            live.run.identity.clock(),
        );
        let cell = watch::Sender::new(PageId("page-sent-err".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let context = page_context(&live, &driver, &events, cell.subscribe(), None);
        let cdp = CdpPage::of(&driver);

        let run_case = async {
            let paused = send_paused(
                &cdp,
                &mut played,
                paused_request_params("req-gone", "net-gone", "http://proxied.test/aborted"),
            )
            .await;
            let reject_continue = async {
                let command = played.command().await;
                assert_eq!(command["method"], "Fetch.continueRequest", "{command}");
                assert!(
                    played
                        .send(&[json!({
                            "id": command["id"],
                            "sessionId": replay::SESSION,
                            "error": {
                                "code": -32000,
                                "message": "Invalid InterceptionId."
                            }
                        })])
                        .await
                );
            };
            tokio::join!(context.intercept(paused, false), reject_continue);

            assert_eq!(
                site_permits_issued.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "site gate must have issued a permit for the paused navigation"
            );
            assert_eq!(
                site_permits_live.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "site gate permit must be released on continue_request error"
            );

            // Prove the single `concurrency: 1` slot was actually returned to Politeness.
            let reacquired =
                tokio::time::timeout(std::time::Duration::from_secs(2), proxy.permit())
                    .await
                    .expect("proxy concurrency slot must not starve after continue_request error")
                    .expect("reacquiring mandatory proxy permit must succeed");
            drop(reacquired);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        store_owner.stop().await;
        drop((context, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
}

/// Shared fixture for Service Worker carried-navigation proxy Permit tests.
struct SwCarriedFixture {
    page_driver: PageDriver,
    page_state: Arc<PageState>,
    sw_context: PageContext,
    sw_cdp: CdpPage,
    sw_played: Played,
    _page_played: Played,
    _page_events: PageEvents,
    _base_ctx: PageContext,
    _sw_driver: PageDriver,
}

type ConnectionDriver = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

fn build_sw_carried_fixture(
    live: &LiveRun,
    proxy: &Arc<crate::proxy::SessionProxy>,
    page_name: &str,
    session_name: &str,
) -> (SwCarriedFixture, ConnectionDriver, ConnectionDriver) {
    use goodfetch_engine::run_trace::RequestLog;
    use goodfetch_protocol::page::SessionId;

    use crate::interception::navigations::{NavigatingPage, Pending};

    let (page_driver, page_played, page_conn) = played_page();
    let page_driver = page_driver.with_proxy(Arc::clone(proxy));
    let (sw_driver, sw_played, sw_conn) = played_page();
    let sw_driver = sw_driver.with_proxy(Arc::clone(proxy));

    let page_cell = watch::Sender::new(PageId(page_name.to_owned()));
    let page_refusals = Refusals::default();
    let page_events = crate::page_events::tests::started(page_cell.subscribe(), &page_driver, live);
    let base_ctx = page_context(
        live,
        &page_driver,
        &page_events,
        page_cell.subscribe(),
        None,
    );
    let page_state = Arc::new(PageState {
        routes: Arc::default(),
        session: Arc::clone(&base_ctx.state.session),
        own_settings: base_ctx.state.own_settings.clone(),
        failure: LeftFailure::default(),
        session_failure: Arc::clone(&base_ctx.state.session_failure),
        cosmetic: None,
        engine_requests: base_ctx.state.engine_requests.clone(),
        navigation: PendingNavigation::default(),
        navigating: Some(NavigatingPage {
            driver: page_driver.clone(),
            refusals: page_refusals,
        }),
        files: Mutex::new(None),
        own: Mutex::new(None),
        lists_on: false,
        filter_lists_off: AtomicBool::new(false),
        lists_version: None,
        scriptlets: None,
        retrying: AtomicBool::new(false),
        navigation_cache_hit: AtomicBool::new(false),
        navigation_observations: Mutex::new(std::collections::VecDeque::new()),
        lists_blocked: AtomicU64::new(0),
        lists_blocked_watermark: AtomicU64::new(0),
        document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
        has_document_list_blocks: AtomicBool::new(false),
        reset_generation: AtomicU64::new(0),
        lists_blocked_wall: AtomicU64::new(0),
        removed_fields: StaticAtomicU16::new(0),
        learned: Arc::new(Learned::default()),
        hook_blocked: Mutex::new(Vec::new()),
        has_hook_blocks: AtomicBool::new(false),
        on_document: None,
        charset_refetch: None,
        bodies: crate::page_events::PageBodies::default(),
        discovery: Mutex::new(None),
        caching: None,
        pending_cache: Mutex::new(None),
        wall_refetch: Mutex::new(None),
        set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
        blocks: Arc::new(crate::blocks::NoBlocks),
        fetch_wanted: AtomicBool::new(true),
        fetch_active: tokio::sync::OnceCell::new(),
        deferred_driver: Mutex::new(None),
        deferred_frames: Mutex::new(crate::interception::DeferredFrames {
            fetch_enabled: true,
            frames: Vec::new(),
        }),
        suppress_favicon: false,
        no_cache_store: Arc::clone(&base_ctx.state.no_cache_store),
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    });
    let pending = Arc::new(Pending::default());
    pending.join(&page_state);

    let sw_context = PageContext::new(
        sw_driver.clone(),
        Sender::ServiceWorker {
            session: SessionId(session_name.to_owned()),
            log: Arc::new(RequestLog::new(&live.run.trace)),
            pending,
        },
        Arc::clone(&base_ctx.state),
        Answers::default(),
        base_ctx.policy.clone(),
        base_ctx.blocking.clone(),
        Refusals::default(),
        base_ctx.run.clone(),
    );
    let sw_cdp = CdpPage::of(&sw_driver);
    (
        SwCarriedFixture {
            page_driver,
            page_state,
            sw_context,
            sw_cdp,
            sw_played,
            _page_played: page_played,
            _page_events: page_events,
            _base_ctx: base_ctx,
            _sw_driver: sw_driver,
        },
        Box::pin(page_conn),
        Box::pin(sw_conn),
    )
}

fn paused_sw_redirect_params(req_id: &str, net_id: &str, url: &str, from: Option<&str>) -> Value {
    let mut params = json!({
        "requestId": req_id,
        "networkId": net_id,
        "frameId": replay::FRAME,
        "resourceType": "Other",
        "request": {
            "url": url,
            "method": "GET",
            "headers": {},
            "initialPriority": "High",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
    });
    if let Some(from) = from {
        params["redirectedRequestId"] = json!(from);
    }
    params
}

fn paused_sw_response_params(
    req_id: &str,
    net_id: &str,
    url: &str,
    status: u16,
    headers: &[(&str, &str)],
) -> Value {
    json!({
        "requestId": req_id,
        "networkId": net_id,
        "frameId": replay::FRAME,
        "resourceType": "Other",
        "responseStatusCode": status,
        "responseStatusText": "",
        "responseHeaders": headers
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect::<Vec<_>>(),
        "request": {
            "url": url,
            "method": "GET",
            "headers": {},
            "initialPriority": "High",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
    })
}

/// Service-worker-carried navigation redirects re-enter `admit_for_worker` on
/// every hop (both automatic CDP redirects and `redirect: "manual"` fresh
/// fetches), release the prior hop's `concurrency: 1` proxy Permit on 3xx,
/// withhold proxied redirect hops unsent on `OpenFailed` and `IoFault::Full`,
/// and run `proxy_answered_carried` on Hop 2 proxy 429 refusals (#4904, B2 + S4).
#[test]
fn proxy_permit_sw_carried_redirects_withhold_and_release() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::{CrashVfs, IoFault};

    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let store_owner_open = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let open_politeness = test_run_politeness(
            &env,
            &live,
            env.home().to_path_buf(),
            &store_owner_open,
            None,
            None,
        );
        let open_powers = ProxyRunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness: open_politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let settings = proxy_test_settings(json!({
            "proxy": { "server": "http://127.0.0.1:3128", "bypass": "direct.test" },
            "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        }));
        let open_proxy = Arc::new(
            SessionProxy::open(
                &settings,
                &open_powers,
                &Opening {
                    session: &SessionId("s-sw-open".to_owned()),
                    ordinal: 1,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens with OpenFailed"),
        );

        // 1. OpenFailed: `direct.test/r` -> 302 -> `proxied.test/after` withholds Hop 2 unsent.
        let (mut fx_open, mut page_conn_1, mut sw_conn_1) =
            build_sw_carried_fixture(&live, &open_proxy, "page-sw-open", "s-sw-open");
        let case_open = async {
            let _waiting = fx_open.page_driver.navigation_waiting(None);
            fx_open
                .page_state
                .navigation
                .started("http://direct.test/r");
            let hop1_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params("req-o1", "net-o1", "http://direct.test/r", None),
            )
            .await;
            tokio::join!(fx_open.sw_context.intercept(hop1_req, false), async {
                let cmd = fx_open.sw_played.command().await;
                assert_eq!(cmd["method"], "Fetch.continueRequest", "{cmd}");
                assert_eq!(cmd["params"]["interceptResponse"], json!(true), "{cmd}");
                assert!(fx_open.sw_played.send(&[answer(&cmd, json!({}))]).await);
            },);
            let hop1_resp = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_response_params(
                    "req-o1",
                    "net-o1",
                    "http://direct.test/r",
                    302,
                    &[("Location", "http://proxied.test/after")],
                ),
            )
            .await;
            tokio::join!(
                fx_open.sw_context.responded(&hop1_resp),
                ack_command(&mut fx_open.sw_played, "Fetch.continueResponse"),
            );
            let hop2_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params(
                    "req-o2",
                    "net-o1",
                    "http://proxied.test/after",
                    Some("req-o1"),
                ),
            )
            .await;
            tokio::join!(
                fx_open.sw_context.intercept(hop2_req, false),
                expect_fail_request(&mut fx_open.sw_played, "Failed"),
            );
            let err = lock(&fx_open.page_state.failure)
                .take()
                .expect("withheld SW redirect hop under OpenFailed must leave page failure");
            assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(!err.retryable());
        };
        tokio::select! {
            biased;
            () = case_open => {}
            () = &mut engine => panic!("engine ended before case_open"),
            () = &mut page_conn_1 => panic!("page_conn_1 ended"),
            () = &mut sw_conn_1 => panic!("sw_conn_1 ended"),
        }
        drop(fx_open);
        tokio::join!(page_conn_1, sw_conn_1);
        store_owner_open.stop().await;

        // 2. Active CrashVfs store (`concurrency: 1`): Hop 1 302 releases Permit 1,
        //    Hop 2a acquires Permit 2 + handles proxy 429, then IoFault::Full withholds
        //    both automatic and `redirect: "manual"` SW redirect hops.
        let store_owner_take = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let vfs = CrashVfs::register(&env.unique_name("sw-redir-take"), env.seed()).unwrap();
        let take_politeness = test_run_politeness(
            &env,
            &live,
            env.home().join("sw-redir-take.sqlite"),
            &store_owner_take,
            Some(vfs.name().to_owned()),
            None,
        );
        let take_powers = ProxyRunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness: take_politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let take_proxy = Arc::new(
            SessionProxy::open(
                &settings,
                &take_powers,
                &Opening {
                    session: &SessionId("s-sw-take".to_owned()),
                    ordinal: 2,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens with CrashVfs"),
        );

        let (mut fx_take, mut page_conn_2, mut sw_conn_2) =
            build_sw_carried_fixture(&live, &take_proxy, "page-sw-take", "s-sw-take");
        let case_take = async {
            let _waiting = fx_take.page_driver.navigation_waiting(None);
            fx_take
                .page_state
                .navigation
                .started("http://proxied.test/h1");
            // Hop 1 takes Permit 1.
            let h1_req = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_redirect_params("req-t1", "net-t1", "http://proxied.test/h1", None),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.intercept(h1_req, false),
                ack_command(&mut fx_take.sw_played, "Fetch.continueRequest"),
            );
            // Hop 1 responds 302 -> releases Permit 1 immediately.
            let h1_resp = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_response_params(
                    "req-t1",
                    "net-t1",
                    "http://proxied.test/h1",
                    302,
                    &[("Location", "http://proxied.test/h2")],
                ),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.responded(&h1_resp),
                ack_command(&mut fx_take.sw_played, "Fetch.continueResponse"),
            );
            // Prove Permit 1 was released before Hop 2 runs.
            let slot = tokio::time::timeout(std::time::Duration::from_secs(2), take_proxy.permit())
                .await
                .expect("302 response on carried SW hop must release concurrency: 1 permit")
                .expect("permit must succeed");
            drop(slot);

            // Hop 2a takes Permit 2 cleanly and meets proxy 429 -> proxy_answered_carried releases Permit 2.
            let h2_req = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_redirect_params(
                    "req-t2",
                    "net-t1",
                    "http://proxied.test/h2",
                    Some("req-t1"),
                ),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.intercept(h2_req, false),
                ack_command(&mut fx_take.sw_played, "Fetch.continueRequest"),
            );
            let h2_resp = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_response_params(
                    "req-t2",
                    "net-t1",
                    "http://proxied.test/h2",
                    429,
                    &[("Proxy-Status", "goodfetch; error=proxy_internal_error")],
                ),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.responded(&h2_resp),
                ack_command(&mut fx_take.sw_played, "Fetch.continueResponse"),
            );
            assert!(
                fx_take.page_state.navigation.take_proxy().is_none(),
                "Hop 2 proxy 429 must consume carried proxy permit via proxy_answered_carried"
            );

            // Hop 3 (`proxied.test/h3`) -> 302 -> `proxied.test/h4`, then IoFault::Full:
            // automatic redirect withholds unsent.
            fx_take
                .page_state
                .navigation
                .started("http://proxied.test/h3");
            let h3_req = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_redirect_params("req-t3", "net-t3", "http://proxied.test/h3", None),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.intercept(h3_req, false),
                ack_command(&mut fx_take.sw_played, "Fetch.continueRequest"),
            );
            let h3_resp = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_response_params(
                    "req-t3",
                    "net-t3",
                    "http://proxied.test/h3",
                    302,
                    &[("Location", "http://proxied.test/h4")],
                ),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.responded(&h3_resp),
                ack_command(&mut fx_take.sw_played, "Fetch.continueResponse"),
            );

            // Inject IoFault::Full -> Hop 4 (redirect: "manual", fresh network_id, no redirectedRequestId)
            // matches via `redirect_to` and withholds unsent with `run_state_unavailable`.
            vfs.fail_at(vfs.operations(), IoFault::Full);
            let h4_manual = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_redirect_params(
                    "req-t4m",
                    "net-t4-manual",
                    "http://proxied.test/h4",
                    None,
                ),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.intercept(h4_manual, false),
                expect_fail_request(&mut fx_take.sw_played, "Failed"),
            );
            let manual_err = lock(&fx_take.page_state.failure)
                .take()
                .expect("manual SW redirect hop under IoFault::Full must leave failure");
            assert_eq!(manual_err.code(), RUN_STATE_UNAVAILABLE.name);

            // Also prove automatic redirect (`net-t3` + `redirectedRequestId: req-t3`) withholds unsent.
            let h4_auto = send_paused(
                &fx_take.sw_cdp,
                &mut fx_take.sw_played,
                paused_sw_redirect_params(
                    "req-t4a",
                    "net-t3",
                    "http://proxied.test/h4",
                    Some("req-t3"),
                ),
            )
            .await;
            tokio::join!(
                fx_take.sw_context.intercept(h4_auto, false),
                expect_fail_request(&mut fx_take.sw_played, "Failed"),
            );
            let auto_err = lock(&fx_take.page_state.failure)
                .take()
                .expect("auto SW redirect hop under IoFault::Full must leave failure");
            assert_eq!(auto_err.code(), RUN_STATE_UNAVAILABLE.name);
        };
        tokio::select! {
            biased;
            () = case_take => {}
            () = &mut engine => panic!("engine ended before case_take"),
            () = &mut page_conn_2 => panic!("page_conn_2 ended"),
            () = &mut sw_conn_2 => panic!("sw_conn_2 ended"),
        }
        drop(fx_take);
        tokio::join!(page_conn_2, sw_conn_2);
        store_owner_take.stop().await;
        drop(live);
        engine.await;
    });
}

/// Service-worker-carried `!paused.responded()` transport failure, `clear_on_close`,
/// and `act_fetch` (`route.fetch()`) all release `concurrency: 1` proxy permits and
/// preserve redirect tracking, and `proxy_refused` skips duplicate Run outcomes when
/// `waiting == true` and `network_id == None` (#4904, S2 + S3 + NIT 1 + NIT 4).
#[test]
fn proxy_permit_sw_carried_error_close_and_route_fetch_release() {
    use goodfetch_engine::runs::outcome::OUTCOME_TARGET;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::{CrashVfs, IoFault};

    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    let (subscriber, captured) =
        goodfetch_test_support::capturing_with_exercise(&[(OUTCOME_TARGET, tracing::Level::TRACE)]);
    tracing::subscriber::with_default(subscriber, || {
        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = LiveRun::start(&env).await;
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let vfs = CrashVfs::register(&env.unique_name("sw-release"), env.seed()).unwrap();
            let politeness = test_run_politeness(
                &env,
                &live,
                env.home().join("sw-release.sqlite"),
                &store_owner,
                Some(vfs.name().to_owned()),
                None,
            );
            let powers = ProxyRunPowers {
                identity: live.run.identity.clone(),
                secrets: live.run.keys.secrets().clone(),
                politeness,
                charging: live.run.charging.clone(),
                refusals: live.run.engine.refusals(),
                plugins: Arc::clone(&live.run.plugins),
            };
            let settings = proxy_test_settings(json!({
                "proxy": { "server": "http://127.0.0.1:3128" },
                "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
            }));
            let proxy = Arc::new(
                SessionProxy::open(
                    &settings,
                    &powers,
                    &Opening {
                        session: &SessionId("s-sw-rel".to_owned()),
                        ordinal: 1,
                        currencies: &[],
                        proxy_kind: None,
                    },
                )
                .await
                .unwrap()
                .expect("SessionProxy opens with CrashVfs"),
            );

            let (mut fx, mut page_conn, mut sw_conn) =
                build_sw_carried_fixture(&live, &proxy, "page-sw-rel", "s-sw-rel");
            let case_sw = async {
                let _waiting = fx.page_driver.navigation_waiting(None);

                // 1. NIT 1: `!paused.responded()` (responseErrorReason) releases permit immediately.
                fx.page_state.navigation.started("http://proxied.test/err");
                let err_req = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_redirect_params(
                        "req-err",
                        "net-err",
                        "http://proxied.test/err",
                        None,
                    ),
                )
                .await;
                tokio::join!(
                    fx.sw_context.intercept(err_req, false),
                    ack_command(&mut fx.sw_played, "Fetch.continueRequest"),
                );
                let err_resp = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    json!({
                        "requestId": "req-err",
                        "networkId": "net-err",
                        "frameId": replay::FRAME,
                        "resourceType": "Other",
                        "responseErrorReason": "Failed",
                        "request": {
                            "url": "http://proxied.test/err",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                    }),
                )
                .await;
                tokio::join!(
                    fx.sw_context.responded(&err_resp),
                    ack_command(&mut fx.sw_played, "Fetch.continueResponse"),
                );
                let slot1 = tokio::time::timeout(std::time::Duration::from_secs(2), proxy.permit())
                    .await
                    .expect(
                        "!paused.responded() on carried SW hop must release concurrency: 1 permit",
                    )
                    .expect("permit must succeed");
                drop(slot1);

                // 2. S2: `act_fetch` (`route.fetch()`) on carried 302 releases Hop 1 permit
                //    AND arms redirect tracking so Hop 2 withholds under IoFault::Full.
                fx.page_state.navigation.started("http://proxied.test/rf1");
                let rf1_req = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_redirect_params(
                        "req-rf1",
                        "net-rf1",
                        "http://proxied.test/rf1",
                        None,
                    ),
                )
                .await;
                let mut held = Held {
                    paused: rf1_req,
                    overrides: Overrides::default(),
                    navigation: false,
                    own_fetch: false,
                    no_cache_store: false,
                };
                let mut stage = Stage::Unanswered;
                let rf1_resp = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_response_params(
                        "req-rf1",
                        "net-rf1",
                        "http://proxied.test/rf1",
                        302,
                        &[("Location", "http://proxied.test/rf2")],
                    ),
                )
                .await;
                drive_sw_act_fetch(
                    &fx.sw_context,
                    &mut fx.sw_played,
                    &mut held,
                    &mut stage,
                    rf1_resp,
                    "stream-rf1",
                )
                .await;
                let slot2 = tokio::time::timeout(std::time::Duration::from_secs(2), proxy.permit())
                    .await
                    .expect("act_fetch on carried 302 must release concurrency: 1 permit")
                    .expect("permit must succeed");
                drop(slot2);
                tokio::task::yield_now().await;

                // Prove `act_fetch` on carried 302 armed `carried_redirects` for `net-rf1`/`req-rf1`:
                // a redirected hop carrying that network/request ID (with a URL distinct from
                // `Location` so `pending.take(url)` cannot match) must still be admitted as carried
                // and take the `concurrency: 1` proxy permit.
                let rf2_req = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_redirect_params(
                        "req-rf2",
                        "net-rf1",
                        "http://proxied.test/rf2-carried",
                        Some("req-rf1"),
                    ),
                )
                .await;
                tokio::join!(fx.sw_context.intercept(rf2_req, false), async {
                    let cmd = fx.sw_played.command().await;
                    assert_eq!(cmd["method"], "Fetch.continueRequest", "{cmd}");
                    assert_eq!(
                        cmd["params"]["interceptResponse"],
                        json!(true),
                        "act_fetch on carried 302 must arm carried_redirects for Hop 2"
                    );
                    assert!(fx.sw_played.send(&[answer(&cmd, json!({}))]).await);
                });
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(50), proxy.permit())
                        .await
                        .is_err(),
                    "carried Hop 2 matched via carried_redirects must hold the concurrency: 1 permit"
                );
                fx.page_state.navigation.ended();
                tokio::task::yield_now().await;

                // 3. S3: `clear_on_close()` releases carried permit and clears `carried_redirects`.
                fx.page_state
                    .navigation
                    .started("http://proxied.test/close-redir");
                let close_redir_req = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_redirect_params(
                        "req-close-1",
                        "net-close-1",
                        "http://proxied.test/close-redir",
                        None,
                    ),
                )
                .await;
                tokio::join!(
                    fx.sw_context.intercept(close_redir_req, false),
                    ack_command(&mut fx.sw_played, "Fetch.continueRequest"),
                );
                let close_redir_resp = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_response_params(
                        "req-close-1",
                        "net-close-1",
                        "http://proxied.test/close-redir",
                        302,
                        &[("Location", "http://proxied.test/close-next")],
                    ),
                )
                .await;
                tokio::join!(
                    fx.sw_context.responded(&close_redir_resp),
                    ack_command(&mut fx.sw_played, "Fetch.continueResponse"),
                );
                fx.page_state
                    .navigation
                    .started("http://proxied.test/close");
                let close_req = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_redirect_params(
                        "req-close",
                        "net-close",
                        "http://proxied.test/close",
                        None,
                    ),
                )
                .await;
                tokio::join!(
                    fx.sw_context.intercept(close_req, false),
                    ack_command(&mut fx.sw_played, "Fetch.continueRequest"),
                );
                fx.sw_context.clear_on_close();
                let slot3 = tokio::time::timeout(std::time::Duration::from_secs(2), proxy.permit())
                    .await
                    .expect("clear_on_close must release carried concurrency: 1 permit")
                    .expect("permit must succeed");
                drop(slot3);
                tokio::task::yield_now().await;

                // A redirect referencing the pre-close `net-close-1`/`req-close-1` key must no
                // longer be treated as carried after `clear_on_close()`.
                let stale_redir = send_paused(
                    &fx.sw_cdp,
                    &mut fx.sw_played,
                    paused_sw_redirect_params(
                        "req-close-after",
                        "net-close-1",
                        "http://proxied.test/close-stale",
                        Some("req-close-1"),
                    ),
                )
                .await;
                tokio::join!(fx.sw_context.intercept(stale_redir, false), async {
                    let cmd = fx.sw_played.command().await;
                    assert_eq!(cmd["method"], "Fetch.continueRequest", "{cmd}");
                    assert_ne!(
                        cmd["params"].get("interceptResponse"),
                        Some(&json!(true)),
                        "clear_on_close must clear carried_redirects so stale hops are not carried"
                    );
                    assert!(fx.sw_played.send(&[answer(&cmd, json!({}))]).await);
                });
                let slot4 = tokio::time::timeout(std::time::Duration::from_secs(2), proxy.permit())
                    .await
                    .expect("non-carried stale redirect after clear_on_close must not take a permit")
                    .expect("permit must succeed");
                drop(slot4);
                tokio::task::yield_now().await;

                // 4. NIT 4: `Sender::Page(_)` with `waiting == true` and NO `networkId`
                //    withholds via `proxy_refused` with 0 duplicate Run outcomes.
                vfs.fail_at(vfs.operations(), IoFault::Full);
                let (p_driver, mut p_played, mut p_conn) = played_page();
                let p_driver = p_driver.with_proxy(Arc::clone(&proxy));
                let p_cell = watch::Sender::new(PageId("page-nit4".to_owned()));
                let p_events =
                    crate::page_events::tests::started(p_cell.subscribe(), &p_driver, &live);
                let p_ctx = page_context(&live, &p_driver, &p_events, p_cell.subscribe(), None);
                let p_cdp = CdpPage::of(&p_driver);
                let nit4_case = async {
                    let _w = p_driver.navigation_waiting(None);
                    let no_net = send_paused(
                        &p_cdp,
                        &mut p_played,
                        json!({
                            "requestId": "req-no-net",
                            "frameId": replay::FRAME,
                            "resourceType": "Document",
                            "request": {
                                "url": "http://proxied.test/no-net",
                                "method": "GET",
                                "headers": {},
                                "initialPriority": "VeryHigh",
                                "referrerPolicy": "strict-origin-when-cross-origin",
                            },
                        }),
                    )
                    .await;
                    tokio::join!(
                        p_ctx.intercept(no_net, false),
                        expect_fail_request(&mut p_played, "Failed"),
                    );
                    let err = lock(&p_ctx.state.failure)
                        .take()
                        .expect("waiting page without network_id must leave run_state_unavailable");
                    assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
                    assert_eq!(
                        count_recorded_outcomes(&captured, RUN_STATE_UNAVAILABLE.name),
                        0,
                        "waiting page without network_id must not emit duplicate Run outcome"
                    );
                };
                tokio::select! {
                    biased;
                    () = nit4_case => {}
                    () = &mut p_conn => panic!("p_conn ended"),
                }
                drop((p_ctx, p_cdp, p_events, p_driver, p_played));
                p_conn.await;
            };
            tokio::select! {
                biased;
                () = case_sw => {}
                () = &mut engine => panic!("engine ended before case_sw"),
                () = &mut page_conn => panic!("page_conn ended"),
                () = &mut sw_conn => panic!("sw_conn ended"),
            }
            drop(fx);
            tokio::join!(page_conn, sw_conn);
            store_owner.stop().await;
            drop(live);
            engine.await;
        });
    });
}

async fn drive_sw_act_fetch(
    sw_context: &PageContext,
    sw_played: &mut Played,
    held: &mut Held,
    stage: &mut Stage,
    resp: PausedRequest,
    stream_name: &str,
) {
    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
    let ((reply, routed), (), ()) = tokio::join!(
        sw_context.act_fetch(held, stage, Overrides::default()),
        async {
            let cont = sw_played.command().await;
            assert_eq!(cont["method"], "Fetch.continueRequest", "{cont}");
            assert!(sw_played.send(&[answer(&cont, json!({}))]).await);
            let _ = sent_tx.send(());
            let stream_cmd = sw_played.command().await;
            assert_eq!(
                stream_cmd["method"], "Fetch.takeResponseBodyAsStream",
                "{stream_cmd}"
            );
            assert!(
                sw_played
                    .send(&[answer(&stream_cmd, json!({ "stream": stream_name }))])
                    .await
            );
            let read_cmd = sw_played.command().await;
            assert_eq!(read_cmd["method"], "IO.read", "{read_cmd}");
            assert!(
                sw_played
                    .send(&[answer(
                        &read_cmd,
                        json!({ "data": "", "eof": true, "base64Encoded": false }),
                    )])
                    .await
            );
            let close_cmd = sw_played.command().await;
            assert_eq!(close_cmd["method"], "IO.close", "{close_cmd}");
            assert!(sw_played.send(&[answer(&close_cmd, json!({}))]).await);
        },
        async {
            let _ = sent_rx.await;
            let waiting = sw_context
                .in_flight
                .take_fetching(resp.id())
                .expect("act_fetch must register response waiter");
            let _ = waiting.response.send(resp);
        },
    );
    assert!(reply.is_ok(), "act_fetch must succeed: {reply:?}");
    assert!(
        routed.is_none(),
        "act_fetch leaves route open for follow-up"
    );
}

/// Regression tests for Service Worker carried navigations routed through
/// `route.continue({ url })`, direct `route.fulfill(3xx)`, post-`route.fetch(200)`
/// `route.fulfill(3xx)`, and post-`route.fetch(200)` `route.abort()` (#4904 R3).
#[test]
fn proxy_permit_sw_carried_route_override_fulfill_and_abort() {
    use std::collections::BTreeMap;

    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::route::AbortReason;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::{CrashVfs, IoFault};

    use crate::interception::answers::Fulfillment;
    use crate::proxy::{Opening, RunPowers as ProxyRunPowers, SessionProxy};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let store_owner_open = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let open_politeness = test_run_politeness(
            &env,
            &live,
            env.home().to_path_buf(),
            &store_owner_open,
            None,
            None,
        );
        let open_powers = ProxyRunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness: open_politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let open_settings = proxy_test_settings(json!({
            "proxy": { "server": "http://127.0.0.1:3128", "bypass": "direct.test" },
            "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        }));
        let open_proxy = Arc::new(
            SessionProxy::open(
                &open_settings,
                &open_powers,
                &Opening {
                    session: &SessionId("s-sw-r3-open".to_owned()),
                    ordinal: 1,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens with OpenFailed"),
        );

        let (mut fx_open, mut page_conn_open, mut sw_conn_open) =
            build_sw_carried_fixture(&live, &open_proxy, "page-sw-r3-open", "s-sw-r3-open");
        let case_open = async {
            let _waiting = fx_open.page_driver.navigation_waiting(None);
            let route_id = RouteId("route-sw-r3".to_owned());

            // 1. B1: `route.continue({ url })` rewriting direct -> proxied still matches
            //    pending navigation via `held.paused.url()` and withholds under OpenFailed.
            fx_open
                .page_state
                .navigation
                .started("http://direct.test/rewrite-start");
            let rw_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params(
                    "req-rw1",
                    "net-rw1",
                    "http://direct.test/rewrite-start",
                    None,
                ),
            )
            .await;
            let mut rw_held = Held {
                paused: rw_req,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut rw_stage = Stage::Unanswered;
            let ((rw_reply, _), ()) = tokio::join!(
                fx_open.sw_context.act(
                    &mut rw_held,
                    &route_id,
                    &mut rw_stage,
                    Answer::Continue(Overrides {
                        url: Some("http://proxied.test/rewritten".to_owned()),
                        ..Overrides::default()
                    }),
                ),
                expect_fail_request(&mut fx_open.sw_played, "Failed"),
            );
            assert!(
                rw_reply.is_ok(),
                "route.continue reply must succeed: {rw_reply:?}"
            );
            let rw_err = lock(&fx_open.page_state.failure)
                .take()
                .expect("rewritten SW hop must leave run_state_unavailable on page");
            assert_eq!(rw_err.code(), RUN_STATE_UNAVAILABLE.name);

            // 2. B2a: Direct `route.fulfill(302)` arms redirect tracking so Hop 2
            //    (both redirected_request_id and `redirect: "manual"`) withholds under OpenFailed.
            fx_open
                .page_state
                .navigation
                .started("http://direct.test/fulfill-start");
            let f1_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params(
                    "req-f1",
                    "net-f1",
                    "http://direct.test/fulfill-start",
                    None,
                ),
            )
            .await;
            let mut f1_held = Held {
                paused: f1_req,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut f1_stage = Stage::Unanswered;
            let mut f1_headers = BTreeMap::new();
            f1_headers.insert(
                "Location".to_owned(),
                "http://proxied.test/fulfill-hop2".to_owned(),
            );
            let ((f1_reply, _), ()) = tokio::join!(
                fx_open.sw_context.act(
                    &mut f1_held,
                    &route_id,
                    &mut f1_stage,
                    Answer::Fulfill(Fulfillment {
                        status: 302,
                        headers: f1_headers,
                        body: String::new(),
                    }),
                ),
                ack_command(&mut fx_open.sw_played, "Fetch.fulfillRequest"),
            );
            assert!(
                f1_reply.is_ok(),
                "direct route.fulfill(302) must succeed: {f1_reply:?}"
            );
            let f2_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params(
                    "req-f2",
                    "net-f1",
                    "http://proxied.test/fulfill-hop2",
                    Some("req-f1"),
                ),
            )
            .await;
            tokio::join!(
                fx_open.sw_context.intercept(f2_req, false),
                expect_fail_request(&mut fx_open.sw_played, "Failed"),
            );
            let f2_err = lock(&fx_open.page_state.failure)
                .take()
                .expect("direct route.fulfill(302) Hop 2 must withhold with run_state_unavailable");
            assert_eq!(f2_err.code(), RUN_STATE_UNAVAILABLE.name);

            // 2b. `redirect: "manual"` after direct `route.fulfill(302)` with fresh networkId.
            fx_open
                .page_state
                .navigation
                .started("http://direct.test/manual-start");
            let manual_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params(
                    "req-fm1",
                    "net-fm1",
                    "http://direct.test/manual-start",
                    None,
                ),
            )
            .await;
            let mut manual_held = Held {
                paused: manual_req,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut manual_stage = Stage::Unanswered;
            let mut manual_headers = BTreeMap::new();
            manual_headers.insert(
                "location".to_owned(),
                "http://proxied.test/manual-hop2".to_owned(),
            );
            let ((manual_reply, _), ()) = tokio::join!(
                fx_open.sw_context.act(
                    &mut manual_held,
                    &route_id,
                    &mut manual_stage,
                    Answer::Fulfill(Fulfillment {
                        status: 302,
                        headers: manual_headers,
                        body: String::new(),
                    }),
                ),
                ack_command(&mut fx_open.sw_played, "Fetch.fulfillRequest"),
            );
            assert!(
                manual_reply.is_ok(),
                "manual route.fulfill(302) must succeed: {manual_reply:?}"
            );
            let manual_next_req = send_paused(
                &fx_open.sw_cdp,
                &mut fx_open.sw_played,
                paused_sw_redirect_params(
                    "req-fm2",
                    "net-fm2-fresh",
                    "http://proxied.test/manual-hop2",
                    None,
                ),
            )
            .await;
            tokio::join!(
                fx_open.sw_context.intercept(manual_next_req, false),
                expect_fail_request(&mut fx_open.sw_played, "Failed"),
            );
            let manual_err = lock(&fx_open.page_state.failure)
                .take()
                .expect("manual route.fulfill(302) Hop 2 must withhold with run_state_unavailable");
            assert_eq!(manual_err.code(), RUN_STATE_UNAVAILABLE.name);
        };
        tokio::select! {
            biased;
            () = case_open => {}
            () = &mut engine => panic!("engine ended before case_open"),
            () = &mut page_conn_open => panic!("page_conn_open ended"),
            () = &mut sw_conn_open => panic!("sw_conn_open ended"),
        }
        drop(fx_open);
        tokio::join!(page_conn_open, sw_conn_open);

        // 3. B2b + NIT 2 under CrashVfs `concurrency: 1`:
        //    - `route.fetch(200)` -> `route.abort()` releases Hop 1 permit.
        //    - `route.fetch(200)` -> `route.fulfill(302)` releases Hop 1 permit AND withholds Hop 2 under IoFault::Full.
        let store_owner_vfs = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let vfs = CrashVfs::register(&env.unique_name("sw-r3-vfs"), env.seed()).unwrap();
        let vfs_politeness = test_run_politeness(
            &env,
            &live,
            env.home().join("sw-r3-vfs.sqlite"),
            &store_owner_vfs,
            Some(vfs.name().to_owned()),
            None,
        );
        let vfs_powers = ProxyRunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness: vfs_politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let vfs_settings = proxy_test_settings(json!({
            "proxy": { "server": "http://127.0.0.1:3128" },
            "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        }));
        let vfs_proxy = Arc::new(
            SessionProxy::open(
                &vfs_settings,
                &vfs_powers,
                &Opening {
                    session: &SessionId("s-sw-r3-vfs".to_owned()),
                    ordinal: 2,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens with CrashVfs"),
        );
        let (mut fx_vfs, mut page_conn_vfs, mut sw_conn_vfs) =
            build_sw_carried_fixture(&live, &vfs_proxy, "page-sw-r3-vfs", "s-sw-r3-vfs");
        let case_vfs = async {
            let _waiting = fx_vfs.page_driver.navigation_waiting(None);
            let route_id = RouteId("route-sw-r3-vfs".to_owned());

            // 3a. NIT 2: `route.fetch(200)` -> `route.abort()` releases concurrency: 1 permit.
            fx_vfs
                .page_state
                .navigation
                .started("http://proxied.test/rf-abort");
            let ab_req = send_paused(
                &fx_vfs.sw_cdp,
                &mut fx_vfs.sw_played,
                paused_sw_redirect_params(
                    "req-ab1",
                    "net-ab1",
                    "http://proxied.test/rf-abort",
                    None,
                ),
            )
            .await;
            let ab_resp = send_paused(
                &fx_vfs.sw_cdp,
                &mut fx_vfs.sw_played,
                paused_sw_response_params(
                    "req-ab1",
                    "net-ab1",
                    "http://proxied.test/rf-abort",
                    200,
                    &[],
                ),
            )
            .await;
            let mut ab_held = Held {
                paused: ab_req,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut ab_stage = Stage::Unanswered;
            drive_sw_act_fetch(
                &fx_vfs.sw_context,
                &mut fx_vfs.sw_played,
                &mut ab_held,
                &mut ab_stage,
                ab_resp,
                "s-ab1",
            )
            .await;
            let ((ab_reply, _), ()) = tokio::join!(
                fx_vfs.sw_context.act(
                    &mut ab_held,
                    &route_id,
                    &mut ab_stage,
                    Answer::Abort(AbortReason::Failed),
                ),
                expect_fail_request(&mut fx_vfs.sw_played, "Failed"),
            );
            assert!(
                ab_reply.is_ok(),
                "post-fetch route.abort must succeed: {ab_reply:?}"
            );
            let slot_ab =
                tokio::time::timeout(std::time::Duration::from_secs(2), vfs_proxy.permit())
                    .await
                    .expect("post-fetch route.abort must release concurrency: 1 permit")
                    .expect("permit must succeed");
            drop(slot_ab);

            // 3b. B2b: `route.fetch(200)` -> `route.fulfill(302)` releases Hop 1 permit
            //     AND arms Hop 2 to withhold unsent under IoFault::Full.
            fx_vfs
                .page_state
                .navigation
                .started("http://proxied.test/rf-200");
            let rf_req = send_paused(
                &fx_vfs.sw_cdp,
                &mut fx_vfs.sw_played,
                paused_sw_redirect_params(
                    "req-rf200",
                    "net-rf200",
                    "http://proxied.test/rf-200",
                    None,
                ),
            )
            .await;
            let rf_resp = send_paused(
                &fx_vfs.sw_cdp,
                &mut fx_vfs.sw_played,
                paused_sw_response_params(
                    "req-rf200",
                    "net-rf200",
                    "http://proxied.test/rf-200",
                    200,
                    &[],
                ),
            )
            .await;
            let mut rf_held = Held {
                paused: rf_req,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut rf_stage = Stage::Unanswered;
            drive_sw_act_fetch(
                &fx_vfs.sw_context,
                &mut fx_vfs.sw_played,
                &mut rf_held,
                &mut rf_stage,
                rf_resp,
                "s-rf200",
            )
            .await;
            let mut rf_headers = BTreeMap::new();
            rf_headers.insert(
                "Location".to_owned(),
                "http://proxied.test/rf-200-hop2".to_owned(),
            );
            let ((rf_reply, _), ()) = tokio::join!(
                fx_vfs.sw_context.act(
                    &mut rf_held,
                    &route_id,
                    &mut rf_stage,
                    Answer::Fulfill(Fulfillment {
                        status: 302,
                        headers: rf_headers,
                        body: String::new(),
                    }),
                ),
                ack_command(&mut fx_vfs.sw_played, "Fetch.fulfillRequest"),
            );
            assert!(
                rf_reply.is_ok(),
                "post-fetch route.fulfill(302) must succeed: {rf_reply:?}"
            );
            let slot_rf =
                tokio::time::timeout(std::time::Duration::from_secs(2), vfs_proxy.permit())
                    .await
                    .expect("post-fetch route.fulfill(302) must release Hop 1 permit")
                    .expect("permit must succeed");
            drop(slot_rf);

            vfs.fail_at(vfs.operations(), IoFault::Full);
            let rf_hop2 = send_paused(
                &fx_vfs.sw_cdp,
                &mut fx_vfs.sw_played,
                paused_sw_redirect_params(
                    "req-rf200-2",
                    "net-rf200",
                    "http://proxied.test/rf-200-hop2",
                    Some("req-rf200"),
                ),
            )
            .await;
            tokio::join!(
                fx_vfs.sw_context.intercept(rf_hop2, false),
                expect_fail_request(&mut fx_vfs.sw_played, "Failed"),
            );
            let rf_err = lock(&fx_vfs.page_state.failure)
                .take()
                .expect("post-fetch route.fulfill(302) Hop 2 must withhold under IoFault::Full");
            assert_eq!(rf_err.code(), RUN_STATE_UNAVAILABLE.name);
        };
        tokio::select! {
            biased;
            () = case_vfs => {}
            () = &mut engine => panic!("engine ended before case_vfs"),
            () = &mut page_conn_vfs => panic!("page_conn_vfs ended"),
            () = &mut sw_conn_vfs => panic!("sw_conn_vfs ended"),
        }
        drop(fx_vfs);
        tokio::join!(page_conn_vfs, sw_conn_vfs);
        store_owner_open.stop().await;
        store_owner_vfs.stop().await;
        drop(live);
        engine.await;
    });
}

/// Reads the observation currently recorded for `network_id` on `state`
/// without consuming it, defaulting to `Live`.
fn peek_observation(
    state: &PageState,
    network_id: &str,
) -> crate::interception::NavigationObservation {
    lock(&state.navigation_observations)
        .iter()
        .find(|(id, _)| id == network_id)
        .map_or(
            crate::interception::NavigationObservation::Live,
            |(_, obs)| *obs,
        )
}

/// Regression for #4900 (B1): during browser-tier WARC replay, routed
/// `route.fetch()` (`fetch_from_recording`) and `route.fulfill()`
/// (`note_routed_document_date`) must record the WARC/HTTP observation
/// timestamp or `Unknown`, never leaving `NavigationObservation::Live` to leak
/// the replay wall clock.
#[test]
fn routed_replay_navigation_preserves_recorded_and_fulfilled_observation_time() {
    use std::collections::BTreeMap;

    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_cache::ResponseSource;
    use goodfetch_engine::response_recording::{Replayed, http_date_from_headers};

    use crate::interception::NavigationObservation;

    let dated_str = "Sat, 10 Jan 2026 08:30:00 GMT";
    let fulfilled_str = "Sun, 11 Jan 2026 09:00:00 GMT";
    let expected_dated =
        http_date_from_headers(&[("Date".to_owned(), dated_str.to_owned())]).unwrap();
    let expected_fulfilled =
        http_date_from_headers(&[("Date".to_owned(), fulfilled_str.to_owned())]).unwrap();

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-replay-obs".to_owned());
        let cell = watch::Sender::new(page_id.clone());
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);

        let replayed = Arc::new(
            Replayed::empty(Masks::new())
                .with_saved_document(
                    &url::Url::parse("https://site.test/dated").unwrap(),
                    200,
                    vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        ("date".to_owned(), dated_str.to_owned()),
                    ],
                    Bytes::from_static(b"<p>1. Februar 2026</p>"),
                )
                .with_saved_document(
                    &url::Url::parse("https://site.test/undated").unwrap(),
                    200,
                    vec![("content-type".to_owned(), "text/html".to_owned())],
                    Bytes::from_static(b"<p>1. Februar 2026</p>"),
                ),
        );
        let caching = Caching::of(
            ResponseSource::default().recording(replayed),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        );
        let ctx = page_context(&live, &driver, &events, cell.subscribe(), caching);
        let live_ctx = page_context(&live, &driver, &events, cell.subscribe(), None);

        let run_case = async {
            // 1. `route.fetch()` on dated WARC entry sets `At(recorded_at)`.
            let held_dated = Held {
                paused: send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("r-dated", "n-dated", "https://site.test/dated"),
                )
                .await,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut stage_dated = Stage::Unanswered;
            let (reply, routed) = ctx
                .fetch_from_recording(&held_dated, &mut stage_dated)
                .await;
            assert!(
                reply.is_ok(),
                "dated fetch_from_recording failed: {reply:?}"
            );
            assert!(routed.is_none());
            assert_eq!(
                peek_observation(&ctx.state, "n-dated"),
                NavigationObservation::At(expected_dated),
                "dated WARC route.fetch() must record recorded_at instead of Live"
            );

            // 2. Post-fetch `route.fulfill()` without HTTP `Date` preserves `At(recorded_at)`.
            let undated_fulfill = super::Fulfillment {
                status: 200,
                headers: BTreeMap::new(),
                body: String::new(),
            };
            ctx.note_routed_document_date(&held_dated, &undated_fulfill, true)
                .await;
            assert_eq!(
                peek_observation(&ctx.state, "n-dated"),
                NavigationObservation::At(expected_dated),
                "post-fetch route.fulfill() without Date must keep WARC recorded_at"
            );

            // 3. `route.fetch()` on undated WARC entry sets `Unknown` (never `Live`).
            let held_undated = Held {
                paused: send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("r-undated", "n-undated", "https://site.test/undated"),
                )
                .await,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut stage_undated = Stage::Unanswered;
            let (reply, _) = ctx
                .fetch_from_recording(&held_undated, &mut stage_undated)
                .await;
            assert!(
                reply.is_ok(),
                "undated fetch_from_recording failed: {reply:?}"
            );
            assert_eq!(
                peek_observation(&ctx.state, "n-undated"),
                NavigationObservation::Unknown,
                "undated WARC route.fetch() must set Unknown, not Live"
            );

            // 4. Direct `route.fulfill()` during replay with HTTP `Date` sets `At(http_date)`.
            ctx.state
                .note_navigation_observation(Some("n-dated"), NavigationObservation::Live);
            let mut dated_headers = BTreeMap::new();
            dated_headers.insert("Date".to_owned(), fulfilled_str.to_owned());
            let dated_fulfill = super::Fulfillment {
                status: 200,
                headers: dated_headers,
                body: String::new(),
            };
            tokio::join!(
                ctx.note_routed_document_date(&held_dated, &dated_fulfill, false),
                ack_command(&mut played, "Page.addScriptToEvaluateOnNewDocument"),
            );
            assert_eq!(
                peek_observation(&ctx.state, "n-dated"),
                NavigationObservation::At(expected_fulfilled),
                "direct replayed route.fulfill() with Date must set At(http_date)"
            );

            // 5. Direct `route.fulfill()` during replay without HTTP `Date` sets `Unknown`
            //    (neither leaking wall clock nor inheriting prior observation).
            ctx.note_routed_document_date(&held_undated, &undated_fulfill, false)
                .await;
            assert_eq!(
                peek_observation(&ctx.state, "n-undated"),
                NavigationObservation::Unknown,
                "direct replayed route.fulfill() without Date must set Unknown"
            );

            // 6. Live (non-replaying) `route.fulfill()` resets prior cached `At(t)` to `Live`.
            live_ctx.state.note_navigation_observation(
                Some("n-dated"),
                NavigationObservation::At(expected_dated),
            );
            live_ctx
                .note_routed_document_date(&held_dated, &undated_fulfill, false)
                .await;
            assert_eq!(
                peek_observation(&live_ctx.state, "n-dated"),
                NavigationObservation::Live,
                "live route.fulfill() after cached hop must reset observation to Live"
            );
        };
        let timed = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            async {
                tokio::select! {
                    biased;
                    () = run_case => {}
                    () = &mut engine => panic!("the engine ended before the test"),
                    () = &mut connection => panic!("the page's connection ended before the test"),
                }
            },
        ))
        .await;
        assert!(timed.is_ok(), "routed replay observation test timed out");
        drop((ctx, live_ctx, cdp, events, driver, played, live));
        tokio::join!(engine, connection);
    });
}

/// Regression for #4900 (B2a): after a main-frame 3xx redirect hop served from
/// Response cache sets `NavigationObservation::At(T1)`, a subsequent live hop
/// (`Source::Network`, `Source::Stale` before 304, or a cache-bypassed hop)
/// must reset `navigation_observation` to `NavigationObservation::Live`.
#[test]
fn served_from_cache_resets_observation_on_live_hop_after_cached_redirect() {
    use goodfetch_engine::response_cache::CacheRequest;

    use crate::cdp::ContinueRequest;
    use crate::interception::NavigationObservation;

    let plain_continue = |id| ContinueRequest {
        id,
        url: None,
        method: None,
        post_data: None,
        headers: None,
        intercept_response: false,
    };

    let mut settings = Map::new();
    settings.insert("cache".to_owned(), json!({ "mode": "revalidate" }));

    with_harness(settings, false, true, |mut h| async move {
        async fn answer_cookies(played: &mut Played) {
            let cmd = played.command().await;
            assert_eq!(cmd["method"], "Network.getCookies");
            assert!(played.send(&[answer(&cmd, json!({ "cookies": [] }))]).await);
        }

        let caching = h
            .context
            .state
            .caching
            .clone()
            .expect("caching enabled under cache.mode=revalidate");

        let redir_url = url::Url::parse("https://site.test/redir").unwrap();
        let redir_req = CacheRequest::new("GET", &redir_url, &[], Bytes::new());
        caching
            .store(
                &redir_req,
                &ResponseHead {
                    status: 302,
                    headers: vec![
                        ("location".to_owned(), "https://site.test/live".to_owned()),
                        (
                            "cache-control".to_owned(),
                            "public, max-age=3600".to_owned(),
                        ),
                    ],
                },
                Bytes::new(),
            )
            .await;

        let stale_url = url::Url::parse("https://site.test/stale").unwrap();
        let stale_req = CacheRequest::new("GET", &stale_url, &[], Bytes::new());
        caching
            .store(
                &stale_req,
                &ResponseHead {
                    status: 200,
                    headers: vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        ("cache-control".to_owned(), "public, max-age=0".to_owned()),
                        ("etag".to_owned(), "\"v1\"".to_owned()),
                    ],
                },
                Bytes::from_static(b"<p>stale</p>"),
            )
            .await;

        // 1. Hop 1: cached 302 redirect sets `NavigationObservation::At(T1)`.
        let held_redir = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-redir-1", "n-redir", "https://site.test/redir"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_redir = plain_continue(held_redir.paused.id().clone());
        let (served, ()) = tokio::join!(
            h.context.served_from_cache(&held_redir, &mut cmd_redir),
            async {
                answer_cookies(&mut h.played).await;
                ack_command(&mut h.played, "Fetch.fulfillRequest").await;
            }
        );
        assert!(served.unwrap(), "cached 302 must be served from cache");
        assert!(
            matches!(
                peek_observation(&h.context.state, "n-redir"),
                NavigationObservation::At(_)
            ),
            "cached 302 hop must set NavigationObservation::At(T1)"
        );

        // 2. Hop 2: `Source::Network` miss must reset to `NavigationObservation::Live`.
        let held_live = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-live-2", "n-redir", "https://site.test/live"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_live = plain_continue(held_live.paused.id().clone());
        let (served, ()) = tokio::join!(
            h.context.served_from_cache(&held_live, &mut cmd_live),
            answer_cookies(&mut h.played),
        );
        assert!(!served.unwrap(), "uncached live hop must go to network");
        assert_eq!(
            peek_observation(&h.context.state, "n-redir"),
            NavigationObservation::Live,
            "live hop after cached 302 must reset observation to Live"
        );

        // 3. Re-arm cached `At(T1)` then hit `Source::Stale`: must reset to `Live` until 304.
        let t1 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_772_000_000);
        h.context
            .state
            .note_navigation_observation(Some("n-stale"), NavigationObservation::At(t1));
        let held_stale = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-stale-3", "n-stale", "https://site.test/stale"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_stale = plain_continue(held_stale.paused.id().clone());
        let (served, ()) = tokio::join!(
            h.context.served_from_cache(&held_stale, &mut cmd_stale),
            answer_cookies(&mut h.played),
        );
        assert!(!served.unwrap(), "stale hop must send conditional request");
        assert_eq!(
            peek_observation(&h.context.state, "n-stale"),
            NavigationObservation::Live,
            "stale hop before 304 must reset prior cached observation to Live"
        );

        // 4. Bypassed cache (`caching == None`) after prior `At(T1)` must reset to `Live`.
        let cell = watch::Sender::new(PageId("page-uncached-obs".to_owned()));
        let uncached_ctx = page_context(
            &h.live,
            &h.context.driver,
            &h.events,
            cell.subscribe(),
            None,
        );
        uncached_ctx
            .state
            .note_navigation_observation(Some("n-uncached"), NavigationObservation::At(t1));
        let held_uncached = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-uncached-4", "n-uncached", "https://site.test/uncached"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_uncached = plain_continue(held_uncached.paused.id().clone());
        assert!(
            !uncached_ctx
                .served_from_cache(&held_uncached, &mut cmd_uncached)
                .await
                .unwrap()
        );
        assert_eq!(
            peek_observation(&uncached_ctx.state, "n-uncached"),
            NavigationObservation::Live,
            "cache-bypassed hop after prior cached hop must reset observation to Live"
        );

        (h, ())
    });
}

/// Regression for #4900 (R3): `serve_fresh_hit`, `serve_recorded` (dated &
/// undated), and `serve_revalidated_hit` must write `navigation_observation`
/// (and `navigation_cache_hit`) strictly BEFORE `Fetch.fulfillRequest` is sent
/// to Chromium, and `Answer::Abort` / handler failure on a main-frame route
/// must reset `navigation_observation` to `Live`.
#[test]
fn serve_paths_write_observation_before_fulfill_and_abort_or_fail_resets_live() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_engine::client::ClientRequestError;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_cache::{CacheRequest, Hit, ResponseHead, ResponseSource};
    use goodfetch_engine::response_recording::Replayed;
    use goodfetch_protocol::page::route::{AbortReason, RouteId};

    use crate::cdp::ContinueRequest;
    use crate::interception::NavigationObservation;

    let plain_continue = |id| ContinueRequest {
        id,
        url: None,
        method: None,
        post_data: None,
        headers: None,
        intercept_response: false,
    };

    let t1 = UNIX_EPOCH + Duration::from_secs(1_772_000_000);
    let t2 = t1 + Duration::from_secs(3_600);
    let mut settings = Map::new();
    settings.insert("cache".to_owned(), json!({ "mode": "revalidate" }));
    with_harness(settings, false, true, |mut h| async move {
        async fn answer_cookies(played: &mut Played) {
            let cmd = played.command().await;
            assert_eq!(cmd["method"], "Network.getCookies");
            assert!(played.send(&[answer(&cmd, json!({ "cookies": [] }))]).await);
        }

        let caching = h
            .context
            .state
            .caching
            .clone()
            .expect("caching enabled under cache.mode=revalidate");
        let fresh_url = url::Url::parse("https://site.test/fresh").unwrap();
        let fresh_req = CacheRequest::new("GET", &fresh_url, &[], Bytes::new());
        caching
            .store(
                &fresh_req,
                &ResponseHead {
                    status: 200,
                    headers: vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        (
                            "cache-control".to_owned(),
                            "public, max-age=3600".to_owned(),
                        ),
                    ],
                },
                Bytes::from_static(b"<p>fresh</p>"),
            )
            .await;

        // 1. `serve_fresh_hit` writes observation + cache_hit BEFORE `Fetch.fulfillRequest` replies.
        let held_fresh = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-fresh", "n-fresh", "https://site.test/fresh"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_fresh = plain_continue(held_fresh.paused.id().clone());
        let state = Arc::clone(&h.context.state);
        let (served, ()) = tokio::join!(
            h.context.served_from_cache(&held_fresh, &mut cmd_fresh),
            async {
                answer_cookies(&mut h.played).await;
                let fulfill = h.played.command().await;
                assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                assert!(
                    matches!(
                        peek_observation(&state, "n-fresh"),
                        NavigationObservation::At(_)
                    ),
                    "serve_fresh_hit must set NavigationObservation::At before Fetch.fulfillRequest completes"
                );
                assert!(
                    state.navigation_cache_hit.load(Ordering::Acquire),
                    "serve_fresh_hit must set navigation_cache_hit before Fetch.fulfillRequest completes"
                );
                assert!(h.played.send(&[answer(&fulfill, json!({}))]).await);
            }
        );
        assert!(served.unwrap());

        // 2. `serve_revalidated_hit` writes observation + cache_hit BEFORE `Fetch.fulfillRequest` replies.
        state.navigation_cache_hit.store(false, Ordering::Release);
        let paused_reval = send_paused(
            &h.cdp,
            &mut h.played,
            paused_request_params("r-reval", "n-reval", "https://site.test/reval"),
        )
        .await;
        let hit = Hit {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/html".to_owned())],
            },
            body: Bytes::from_static(b"<p>reval</p>"),
            fetched_at: t2,
            run_id: None,
        };
        let (answered, ()) = tokio::join!(
            h.context
                .serve_revalidated_hit(&paused_reval, "GET", true, hit),
            async {
                let fulfill = h.played.command().await;
                assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                assert_eq!(
                    peek_observation(&state, "n-reval"),
                    NavigationObservation::At(t2),
                    "serve_revalidated_hit must set NavigationObservation::At(t2) before Fetch.fulfillRequest completes"
                );
                assert!(
                    state.navigation_cache_hit.load(Ordering::Acquire),
                    "serve_revalidated_hit must set navigation_cache_hit before Fetch.fulfillRequest completes"
                );
                assert!(h.played.send(&[answer(&fulfill, json!({}))]).await);
            }
        );
        assert!(answered);

        // 3. `Answer::Abort` after a main-frame routed fetch resets `n-abort` to `Live`.
        state.note_navigation_observation(Some("n-abort"), NavigationObservation::At(t1));
        let mut held_abort = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-abort", "n-abort", "https://site.test/abort"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut stage_abort = Stage::Unanswered;
        let route_id = RouteId("route-abort".to_owned());
        let ((reply, _), ()) = tokio::join!(
            h.context.act(
                &mut held_abort,
                &route_id,
                &mut stage_abort,
                Answer::Abort(AbortReason::Aborted),
            ),
            async {
                let fail = h.played.command().await;
                assert_eq!(fail["method"], "Fetch.failRequest");
                assert_eq!(
                    peek_observation(&state, "n-abort"),
                    NavigationObservation::Live,
                    "Answer::Abort must reset navigation_observation to Live before Fetch.failRequest"
                );
                assert!(h.played.send(&[answer(&fail, json!({}))]).await);
            }
        );
        assert!(reply.is_ok());

        // 4. Route handler failure (`ended` `Err(Failed)`) resets `n-fail` to `Live`.
        state.note_navigation_observation(Some("n-fail"), NavigationObservation::Unknown);
        let held_fail = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-fail", "n-fail", "https://site.test/fail"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let pattern = crate::url_pattern::UrlPattern::glob("https://site.test/*")
            .expect("invariant: valid glob pattern");
        let route = Arc::new(crate::interception::routes::Route::new(
            pattern,
            h.live.client.clone(),
            goodfetch_protocol::jsonrpc::RequestId::Number(99),
        ));
        let (_, ()) = tokio::join!(
            h.context.ended(
                &route,
                &held_fail,
                &Stage::Unanswered,
                Err(ClientRequestError::Failed {
                    code: "handler_failed".to_owned(),
                    message: "boom".to_owned(),
                    details: Map::new(),
                    retryable: false,
                }),
            ),
            async {
                let fail = h.played.command().await;
                assert_eq!(fail["method"], "Fetch.failRequest");
                assert_eq!(
                    peek_observation(&state, "n-fail"),
                    NavigationObservation::Live,
                    "failed main-frame route handler must reset navigation_observation to Live before Fetch.failRequest"
                );
                assert!(h.played.send(&[answer(&fail, json!({}))]).await);
            }
        );

        // 5. Blocked/refused Hop 2 on same `network_id` after cached 302 Hop 1 clears
        //    `n-redir` before early refusal in `send_on`, and `Taken::Refused` clears too.
        state.note_navigation_observation(Some("n-redir"), NavigationObservation::At(t1));
        let held_refused_hop2 = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-redir-2", "n-redir", "ftp://site.test/hop2"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let (hop2_res, ()) = tokio::join!(h.context.send_on(&held_refused_hop2, false), async {
            let fail = h.played.command().await;
            assert_eq!(fail["method"], "Fetch.failRequest");
            assert_eq!(
                peek_observation(&state, "n-redir"),
                NavigationObservation::Live,
                "refused Hop 2 after cached 302 must clear prior observation before Fetch.failRequest"
            );
            assert!(h.played.send(&[answer(&fail, json!({}))]).await);
        });
        assert!(hop2_res.is_err(), "disallowed Hop 2 must be refused");

        state.note_navigation_observation(Some("n-taken-ref"), NavigationObservation::Unknown);
        let held_taken_refused = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-taken-ref", "n-taken-ref", "https://site.test/ref"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let ((), ()) = tokio::join!(
            h.context
                .send_on_fetched(&held_taken_refused, &Taken::Refused, None),
            async {
                let fail = h.played.command().await;
                assert_eq!(fail["method"], "Fetch.failRequest");
                assert_eq!(
                    peek_observation(&state, "n-taken-ref"),
                    NavigationObservation::Live,
                    "Taken::Refused must clear observation to Live before Fetch.failRequest"
                );
                assert!(h.played.send(&[answer(&fail, json!({}))]).await);
            }
        );

        // 6. `serve_recorded` (dated and undated WARC replay) sets observation BEFORE `Fetch.fulfillRequest`.
        let replayed = Arc::new(
            Replayed::empty(Masks::new())
                .with_saved_document(
                    &url::Url::parse("https://site.test/dated").unwrap(),
                    200,
                    vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        (
                            "date".to_owned(),
                            "Wed, 25 Feb 2026 10:13:20 GMT".to_owned(),
                        ),
                    ],
                    Bytes::from_static(b"<p>dated</p>"),
                )
                .with_saved_document(
                    &url::Url::parse("https://site.test/undated").unwrap(),
                    200,
                    vec![("content-type".to_owned(), "text/html".to_owned())],
                    Bytes::from_static(b"<p>undated</p>"),
                ),
        );
        let replay_caching = Caching::of(
            ResponseSource::default().recording(replayed),
            "test",
            h.live.run.identity.id().clone(),
            h.live.run.identity.clock(),
        );
        let replay_cell = watch::Sender::new(PageId("page-replay-fulfill".to_owned()));
        let replay_ctx = page_context(
            &h.live,
            &h.context.driver,
            &h.events,
            replay_cell.subscribe(),
            replay_caching,
        );
        let replay_state = Arc::clone(&replay_ctx.state);

        let held_dated = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-rec-1", "n-rec-1", "https://site.test/dated"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_dated = plain_continue(held_dated.paused.id().clone());
        let (served, ()) = tokio::join!(
            replay_ctx.served_from_cache(&held_dated, &mut cmd_dated),
            async {
                let fulfill = h.played.command().await;
                assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                assert!(
                    matches!(
                        peek_observation(&replay_state, "n-rec-1"),
                        NavigationObservation::At(_)
                    ),
                    "dated serve_recorded must set NavigationObservation::At before Fetch.fulfillRequest completes"
                );
                assert!(h.played.send(&[answer(&fulfill, json!({}))]).await);
            }
        );
        assert!(served.unwrap());

        let held_undated = Held {
            paused: send_paused(
                &h.cdp,
                &mut h.played,
                paused_request_params("r-rec-2", "n-rec-2", "https://site.test/undated"),
            )
            .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let mut cmd_undated = plain_continue(held_undated.paused.id().clone());
        let (served, ()) = tokio::join!(
            replay_ctx.served_from_cache(&held_undated, &mut cmd_undated),
            async {
                let fulfill = h.played.command().await;
                assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                assert_eq!(
                    peek_observation(&replay_state, "n-rec-2"),
                    NavigationObservation::Unknown,
                    "undated serve_recorded must set NavigationObservation::Unknown before Fetch.fulfillRequest completes"
                );
                assert!(h.played.send(&[answer(&fulfill, json!({}))]).await);
            }
        );
        assert!(served.unwrap());
        // Both `n-rec-1` and `n-rec-2` remain independently preserved under their own keys!
        assert!(matches!(
            peek_observation(&replay_state, "n-rec-1"),
            NavigationObservation::At(_)
        ));
        assert_eq!(
            peek_observation(&replay_state, "n-rec-2"),
            NavigationObservation::Unknown
        );

        (h, ())
    });
}

#[test]
fn session_no_cache_store_shared_with_worker_and_gates_may_store() {
    use goodfetch_engine::response_cache::{
        CacheRequest, Capture, Capturing, Lookup, Partition, ResponseCache, ResponseSource,
    };
    use goodfetch_engine::settings::Values;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::response_cache::CacheMode;

    use crate::cdp::ContinueRequest;
    use crate::interception::{Interception, worker_page_state};

    #[derive(Debug, Default)]
    struct RecordedUrls(Mutex<Vec<(String, Vec<u8>)>>);

    impl Capture for RecordedUrls {
        fn capture(
            &self,
            request: CacheRequest,
            _head: ResponseHead,
            body: Bytes,
            _truncated: bool,
            _recorded_at: std::time::SystemTime,
        ) -> Capturing<'_> {
            lock(&self.0).push((request.url, body.to_vec()));
            Box::pin(async { 1_u64 })
        }

        fn mark_truncated(&self, _sequence: u64) {}
    }

    let plain_continue = |id| ContinueRequest {
        id,
        url: None,
        method: None,
        post_data: None,
        headers: None,
        intercept_response: false,
    };

    runtime().block_on(async {
        async fn answer_cookies(played: &mut Played) {
            let cmd = played.command().await;
            assert_eq!(cmd["method"], "Network.getCookies");
            assert!(played.send(&[answer(&cmd, json!({ "cookies": [] }))]).await);
        }

        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let cache_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let cache = ResponseCache::of(
            env.home().join("cache-no-store"),
            None,
            Arc::clone(&cache_owner),
            goodfetch_counted_work::CountedWork::default(),
        );
        let caching = Caching::of(
            ResponseSource::of(&cache, CacheMode::Revalidate),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        )
        .expect("revalidate caching enabled");

        let interception = Interception::default();
        let session = SessionInterception::new(
            SessionId("s-warm".to_owned()),
            None,
            None,
            false,
            false,
            Values::default(),
        )
        .with_caching(Some(Arc::clone(&caching)));

        let policy =
            Policy::new(&["*"], &[] as &[&str]).expect("invariant: `*` is a valid host pattern");
        let blocking = Blocking {
            never_block: Arc::new(NeverBlock::new()),
            lists: None,
            choices: goodfetch_clean_up_rules::matching::Choices::default(),
            work: goodfetch_counted_work::CountedWork::default(),
        };
        let run = RunPowers::new(
            live.run.identity.clone(),
            live.run.state.clone(),
            live.run.trace.clone(),
            live.run.warnings.clone(),
            live.run.keys.secrets().clone(),
            live.run.governor.clone(),
        );

        let (page_driver, mut page_played, mut page_conn) = played_page();
        let (worker_driver, mut worker_played, mut worker_conn) = played_page();
        let page_cdp = CdpPage::of(&page_driver);
        let worker_cdp = CdpPage::of(&worker_driver);

        // Create both page and worker states BEFORE arming `suppress_cache_stores`.
        let page_state = Arc::new(crate::interception::tests::state_of(&session, None));
        let worker_state =
            worker_page_state(&interception.shared, &session, &run, &policy, &blocking);

        let page_id_cell = watch::Sender::new(PageId("page-warm".to_owned()));
        let page_ctx = PageContext::new(
            page_driver.clone(),
            Sender::Page(page_id_cell.subscribe()),
            Arc::clone(&page_state),
            Answers::default(),
            policy.clone(),
            blocking.clone(),
            Refusals::default(),
            run.clone(),
        );
        let worker_ctx = PageContext::new(
            worker_driver.clone(),
            Sender::ServiceWorker {
                session: SessionId("s-warm".to_owned()),
                log: Arc::new(goodfetch_engine::run_trace::RequestLog::new(
                    &live.run.trace,
                )),
                pending: Arc::default(),
            },
            Arc::clone(&worker_state),
            Answers::default(),
            policy.clone(),
            blocking.clone(),
            Refusals::default(),
            run.clone(),
        );

        let run_case = async {
            assert!(!page_state.cache_store_suppressed());
            assert!(!worker_state.cache_store_suppressed());

            // 1. Arm Session-level RAII guard: page, pre-existing worker, AND
            //    late-attached worker all observe suppression active and skip
            //    response-stage interception on `Source::Network`.
            let guard = session.suppress_cache_stores();
            let late_worker_state =
                worker_page_state(&interception.shared, &session, &run, &policy, &blocking);
            assert!(page_state.cache_store_suppressed());
            assert!(worker_state.cache_store_suppressed());
            assert!(late_worker_state.cache_store_suppressed());

            let held_page = Held {
                paused: send_paused(
                    &page_cdp,
                    &mut page_played,
                    paused_request_params("r-warm-page", "n-warm-page", "https://site.test/warm"),
                )
                .await,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_page = plain_continue(held_page.paused.id().clone());
            let (served, ()) = tokio::join!(
                page_ctx.served_from_cache(&held_page, &mut cmd_page),
                answer_cookies(&mut page_played),
            );
            assert!(!served.unwrap());
            assert!(
                !cmd_page.intercept_response,
                "page must not intercept response when no_cache_store is armed and not recording"
            );
            assert!(super::in_flight::tests::storing_is_empty(
                &page_ctx.in_flight
            ));

            let held_worker = Held {
                paused: send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_subresource_params(
                        "r-warm-sw",
                        "n-warm-sw",
                        "https://site.test/sw.js",
                        "Other",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_worker = plain_continue(held_worker.paused.id().clone());
            let (served, ()) = tokio::join!(
                worker_ctx.served_from_cache(&held_worker, &mut cmd_worker),
                answer_cookies(&mut worker_played),
            );
            assert!(!served.unwrap());
            assert!(
                !cmd_worker.intercept_response,
                "worker must share Session no_cache_store and skip response interception"
            );
            assert!(super::in_flight::tests::storing_is_empty(
                &worker_ctx.in_flight
            ));

            // 2. Dropping the RAII guard restores normal cache interception for
            //    both page and worker.
            drop(guard);
            assert!(!page_state.cache_store_suppressed());
            assert!(!worker_state.cache_store_suppressed());
            assert!(!late_worker_state.cache_store_suppressed());

            let held_after_page = Held {
                paused: send_paused(
                    &page_cdp,
                    &mut page_played,
                    paused_request_params(
                        "r-after-page",
                        "n-after-page",
                        "https://site.test/after",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_after_page = plain_continue(held_after_page.paused.id().clone());
            let (served, ()) = tokio::join!(
                page_ctx.served_from_cache(&held_after_page, &mut cmd_after_page),
                answer_cookies(&mut page_played),
            );
            assert!(!served.unwrap());
            assert!(
                cmd_after_page.intercept_response,
                "page must resume cache response interception after guard drops"
            );
            assert!(super::in_flight::tests::has_storing(
                &page_ctx.in_flight,
                held_after_page.paused.id()
            ));

            let held_after_worker = Held {
                paused: send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_subresource_params(
                        "r-after-sw",
                        "n-after-sw",
                        "https://site.test/sw-after.js",
                        "Other",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_after_worker = plain_continue(held_after_worker.paused.id().clone());
            let (served, ()) = tokio::join!(
                worker_ctx.served_from_cache(&held_after_worker, &mut cmd_after_worker),
                answer_cookies(&mut worker_played),
            );
            assert!(!served.unwrap());
            assert!(
                cmd_after_worker.intercept_response,
                "worker must resume cache response interception after guard drops"
            );
            assert!(super::in_flight::tests::has_storing(
                &worker_ctx.in_flight,
                held_after_worker.paused.id()
            ));

            // 3. Recording mode (`recording || !no_cache_store`): even while
            //    `no_cache_store` is armed, response interception stays active
            //    so responses are captured into the Response recording without
            //    being written to the Response cache.
            let captured = Arc::new(RecordedUrls::default());
            let rec_caching = Caching::of(
                ResponseSource::of(&cache, CacheMode::Revalidate)
                    .capturing(Arc::clone(&captured) as Arc<dyn Capture>),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            )
            .expect("recording + revalidate caching enabled");
            let rec_session = SessionInterception::new(
                SessionId("s-warm-rec".to_owned()),
                None,
                None,
                false,
                false,
                Values::default(),
            )
            .with_caching(Some(rec_caching));
            let _rec_guard = rec_session.suppress_cache_stores();
            let rec_state = Arc::new(crate::interception::tests::state_of(&rec_session, None));
            let rec_page_id_cell = watch::Sender::new(PageId("page-warm-rec".to_owned()));
            let rec_ctx = PageContext::new(
                page_driver.clone(),
                Sender::Page(rec_page_id_cell.subscribe()),
                rec_state,
                Answers::default(),
                policy.clone(),
                blocking.clone(),
                Refusals::default(),
                run.clone(),
            );
            let held_rec = Held {
                paused: send_paused(
                    &page_cdp,
                    &mut page_played,
                    paused_subresource_params(
                        "r-rec-warm",
                        "n-rec-warm",
                        "https://site.test/warm-recorded",
                        "Fetch",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_rec = plain_continue(held_rec.paused.id().clone());
            let (served, ()) = tokio::join!(
                rec_ctx.served_from_cache(&held_rec, &mut cmd_rec),
                answer_cookies(&mut page_played),
            );
            assert!(!served.unwrap());
            assert!(
                cmd_rec.intercept_response,
                "recording must keep response interception active even when no_cache_store is set"
            );
            assert!(super::in_flight::tests::has_storing(
                &rec_ctx.in_flight,
                held_rec.paused.id()
            ));

            let paused_resp = send_paused(
                &page_cdp,
                &mut page_played,
                paused_response_params(
                    "r-rec-warm",
                    "n-rec-warm",
                    replay::FRAME,
                    "https://site.test/warm-recorded",
                    200,
                    &[
                        ("content-type", "text/plain"),
                        ("cache-control", "public, max-age=3600"),
                    ],
                ),
            )
            .await;
            tokio::join!(rec_ctx.responded(&paused_resp), async {
                let get_body = page_played.command().await;
                assert_eq!(get_body["method"], "Fetch.getResponseBody");
                assert!(
                    page_played
                        .send(&[answer(
                            &get_body,
                            json!({
                                "body": BASE64.encode(b"recorded-body"),
                                "base64Encoded": true,
                            }),
                        )])
                        .await
                );
                ack_command(&mut page_played, "Fetch.continueResponse").await;
            });

            assert_eq!(
                lock(&captured.0).clone(),
                vec![(
                    "https://site.test/warm-recorded".to_owned(),
                    b"recorded-body".to_vec(),
                )],
                "recording must still capture warm-up responses"
            );
            let check_req = CacheRequest::new(
                "GET",
                &"https://site.test/warm-recorded".parse().unwrap(),
                &[],
                Bytes::new(),
            );
            let lookup = cache
                .lookup(
                    &Partition {
                        person: "test".to_owned(),
                        ..Partition::default()
                    },
                    &check_req,
                    live.run.identity.clock().wall(),
                )
                .await;
            assert!(
                matches!(lookup, Lookup::Miss),
                "no_cache_store must keep recorded warm-up response out of ResponseCache"
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut page_conn => panic!("page connection ended before test"),
            () = &mut worker_conn => panic!("worker connection ended before test"),
        }
        cache_owner.stop().await;
        drop((
            page_ctx,
            worker_ctx,
            page_cdp,
            worker_cdp,
            page_driver,
            worker_driver,
            live,
        ));
        tokio::join!(engine, page_conn, worker_conn);
    });
}

#[test]
fn no_cache_store_guards_use_refcount_for_overlapping_scopes() {
    use goodfetch_engine::settings::Values;
    use goodfetch_protocol::page::SessionId;

    let session = SessionInterception::new(
        SessionId("s-refcount".to_owned()),
        None,
        None,
        false,
        false,
        Values::default(),
    );
    assert!(!crate::interception::tests::cache_store_suppressed(
        &session
    ));

    let outer = session.suppress_cache_stores();
    assert!(crate::interception::tests::cache_store_suppressed(&session));

    let inner = session.suppress_cache_stores();
    assert!(crate::interception::tests::cache_store_suppressed(&session));

    // Dropping the outer guard first must NOT clobber the still-active inner guard.
    drop(outer);
    assert!(
        crate::interception::tests::cache_store_suppressed(&session),
        "dropping an outer NoCacheStoreGuard out of order must keep suppression armed while inner guard lives"
    );

    drop(inner);
    assert!(
        !crate::interception::tests::cache_store_suppressed(&session),
        "dropping the last NoCacheStoreGuard must clear suppression"
    );
}

#[derive(Debug, Default)]
struct WarmUpRecordedUrls(Mutex<Vec<(String, Vec<u8>)>>);

impl goodfetch_engine::response_cache::Capture for WarmUpRecordedUrls {
    fn capture(
        &self,
        request: goodfetch_engine::response_cache::CacheRequest,
        _head: ResponseHead,
        body: Bytes,
        _truncated: bool,
        _recorded_at: std::time::SystemTime,
    ) -> goodfetch_engine::response_cache::Capturing<'_> {
        lock(&self.0).push((request.url, body.to_vec()));
        Box::pin(async { 1_u64 })
    }

    fn mark_truncated(&self, _sequence: u64) {}
}

struct WarmUpWorkerFixture {
    interception: crate::interception::Interception,
    policy: Policy,
    blocking: Blocking,
    run: RunPowers,
    trace: goodfetch_engine::run_trace::RunTrace,
}

impl WarmUpWorkerFixture {
    fn new(live: &LiveRun) -> Self {
        Self {
            interception: crate::interception::Interception::default(),
            policy: Policy::new(&["*"], &[] as &[&str])
                .expect("invariant: `*` is a valid host pattern"),
            blocking: Blocking {
                never_block: Arc::new(NeverBlock::new()),
                lists: None,
                choices: goodfetch_clean_up_rules::matching::Choices::default(),
                work: goodfetch_counted_work::CountedWork::default(),
            },
            run: RunPowers::new(
                live.run.identity.clone(),
                live.run.state.clone(),
                live.run.trace.clone(),
                live.run.warnings.clone(),
                live.run.keys.secrets().clone(),
                live.run.governor.clone(),
            ),
            trace: live.run.trace.clone(),
        }
    }

    fn worker_context(
        &self,
        session_id: &str,
        caching: Arc<Caching>,
        driver: &PageDriver,
    ) -> (SessionInterception, Arc<PageContext>) {
        let session = SessionInterception::new(
            goodfetch_protocol::page::SessionId(session_id.to_owned()),
            None,
            None,
            false,
            false,
            goodfetch_engine::settings::Values::default(),
        )
        .with_caching(Some(caching));
        let state = crate::interception::worker_page_state(
            &self.interception.shared,
            &session,
            &self.run,
            &self.policy,
            &self.blocking,
        );
        let ctx = Arc::new(PageContext::new(
            driver.clone(),
            Sender::ServiceWorker {
                session: goodfetch_protocol::page::SessionId(session_id.to_owned()),
                log: Arc::new(goodfetch_engine::run_trace::RequestLog::new(&self.trace)),
                pending: Arc::default(),
            },
            state,
            Answers::default(),
            self.policy.clone(),
            self.blocking.clone(),
            Refusals::default(),
            self.run.clone(),
        ));
        (session, ctx)
    }
}

#[test]
fn in_flight_warm_up_worker_requests_never_leak_into_response_cache_after_guard_drop() {
    use goodfetch_engine::response_cache::{
        CacheRequest, Capture, Lookup, Partition, ResponseCache, ResponseSource,
    };
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::response_cache::CacheMode;

    use crate::cdp::ContinueRequest;

    let plain_continue = |id| ContinueRequest {
        id,
        url: None,
        method: None,
        post_data: None,
        headers: None,
        intercept_response: false,
    };

    runtime().block_on(async {
        async fn answer_cookies(played: &mut Played) {
            let cmd = played.command().await;
            assert_eq!(cmd["method"], "Network.getCookies");
            assert!(played.send(&[answer(&cmd, json!({ "cookies": [] }))]).await);
        }

        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let cache_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let cache = ResponseCache::of(
            env.home().join("cache-b2-inflight"),
            None,
            Arc::clone(&cache_owner),
            goodfetch_counted_work::CountedWork::default(),
        );
        let partition = Partition {
            person: "test".to_owned(),
            ..Partition::default()
        };
        let fixture = WarmUpWorkerFixture::new(&live);
        let (worker_driver, mut worker_played, mut worker_conn) = played_page();
        let worker_cdp = CdpPage::of(&worker_driver);

        let run_case = async {
            // 1. Recording mode: worker request starts while `NoCacheStoreGuard`
            //    is armed, enters `storing` for recording, guard drops BEFORE
            //    the 200 OK arrives -> response MUST still be recorded, MUST
            //    NOT be written to ResponseCache.
            let captured = Arc::new(WarmUpRecordedUrls::default());
            let rec_caching = Caching::of(
                ResponseSource::of(&cache, CacheMode::Revalidate)
                    .capturing(Arc::clone(&captured) as Arc<dyn Capture>),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            )
            .expect("recording + revalidate caching enabled");
            let (rec_session, rec_worker_ctx) =
                fixture.worker_context("s-b2-rec", rec_caching, &worker_driver);

            let rec_guard = rec_session.suppress_cache_stores();
            let held_rec = Held {
                paused: send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_subresource_params(
                        "r-b2-rec",
                        "n-b2-rec",
                        "https://site.test/sw-inflight-rec",
                        "Fetch",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_rec = plain_continue(held_rec.paused.id().clone());
            let (served, ()) = tokio::join!(
                rec_worker_ctx.served_from_cache(&held_rec, &mut cmd_rec),
                answer_cookies(&mut worker_played),
            );
            assert!(!served.unwrap());
            assert!(cmd_rec.intercept_response);
            assert!(super::in_flight::tests::has_storing(
                &rec_worker_ctx.in_flight,
                held_rec.paused.id()
            ));

            // Warm-up finishes and drops its guard while the worker fetch is in flight.
            drop(rec_guard);

            let paused_rec_resp = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_response_params(
                    "r-b2-rec",
                    "n-b2-rec",
                    replay::FRAME,
                    "https://site.test/sw-inflight-rec",
                    200,
                    &[
                        ("content-type", "text/plain"),
                        ("cache-control", "public, max-age=3600"),
                    ],
                ),
            )
            .await;
            tokio::join!(rec_worker_ctx.responded(&paused_rec_resp), async {
                let get_body = worker_played.command().await;
                assert_eq!(get_body["method"], "Fetch.getResponseBody");
                assert!(
                    worker_played
                        .send(&[answer(
                            &get_body,
                            json!({
                                "body": BASE64.encode(b"sw-inflight-warm-body"),
                                "base64Encoded": true,
                            }),
                        )])
                        .await
                );
                ack_command(&mut worker_played, "Fetch.continueResponse").await;
            });

            assert_eq!(
                lock(&captured.0).clone(),
                vec![(
                    "https://site.test/sw-inflight-rec".to_owned(),
                    b"sw-inflight-warm-body".to_vec(),
                )],
                "recording must still capture in-flight warm-up worker response"
            );
            let rec_check = CacheRequest::new(
                "GET",
                &"https://site.test/sw-inflight-rec".parse().unwrap(),
                &[],
                Bytes::new(),
            );
            let rec_lookup = cache
                .lookup(&partition, &rec_check, live.run.identity.clock().wall())
                .await;
            assert!(
                matches!(rec_lookup, Lookup::Miss),
                "in-flight warm-up worker request must not write to ResponseCache after guard drops"
            );

            // 2. Plain CacheMode::Revalidate + pre-seeded stale entry: worker
            //    request starts during warm-up and its 200 OK arrives after
            //    guard drops -> must NOT inject conditional headers or write
            //    the unjudged 200 OK body into ResponseCache.
            let plain_caching = Caching::of(
                ResponseSource::of(&cache, CacheMode::Revalidate),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            )
            .expect("revalidate caching enabled");
            let stale_url = "https://site.test/sw-stale.js";
            let stale_req = CacheRequest::new("GET", &stale_url.parse().unwrap(), &[], Bytes::new());
            plain_caching
                .store(
                    &stale_req,
                    &ResponseHead {
                        status: 200,
                        headers: vec![
                            ("content-type".to_owned(), "application/javascript".to_owned()),
                            ("cache-control".to_owned(), "public, max-age=0".to_owned()),
                            ("etag".to_owned(), "\"v1\"".to_owned()),
                        ],
                    },
                    Bytes::from_static(b"stale-v1"),
                )
                .await;
            assert!(matches!(
                cache
                    .lookup(&partition, &stale_req, live.run.identity.clock().wall())
                    .await,
                Lookup::Stale(_)
            ));

            let (plain_session, plain_worker_ctx) =
                fixture.worker_context("s-b2-plain", Arc::clone(&plain_caching), &worker_driver);

            let stale_guard = plain_session.suppress_cache_stores();
            let held_stale = Held {
                paused: send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_subresource_params("r-b2-stale", "n-b2-stale", stale_url, "Other"),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_stale = plain_continue(held_stale.paused.id().clone());
            let (served, ()) = tokio::join!(
                plain_worker_ctx.served_from_cache(&held_stale, &mut cmd_stale),
                answer_cookies(&mut worker_played),
            );
            assert!(!served.unwrap());
            drop(stale_guard);

            if cmd_stale.intercept_response {
                let paused_stale_resp = send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_response_params(
                        "r-b2-stale",
                        "n-b2-stale",
                        replay::FRAME,
                        stale_url,
                        200,
                        &[
                            ("content-type", "application/javascript"),
                            ("cache-control", "public, max-age=3600"),
                            ("etag", "\"v2\""),
                        ],
                    ),
                )
                .await;
                tokio::join!(plain_worker_ctx.responded(&paused_stale_resp), async {
                    let get_body = worker_played.command().await;
                    assert_eq!(get_body["method"], "Fetch.getResponseBody");
                    assert!(
                        worker_played
                            .send(&[answer(
                                &get_body,
                                json!({
                                    "body": BASE64.encode(b"unjudged-warm-v2"),
                                    "base64Encoded": true,
                                }),
                            )])
                            .await
                    );
                    ack_command(&mut worker_played, "Fetch.continueResponse").await;
                });
            }
            assert!(
                cmd_stale.headers.is_none() && !cmd_stale.intercept_response,
                "stale warm-up request must not inject conditional revalidation headers or intercept response when not recording"
            );
            assert!(
                matches!(
                    cache
                        .lookup(&partition, &stale_req, live.run.identity.clock().wall())
                        .await,
                    Lookup::Stale(_)
                ),
                "stale entry must remain stale and never be overwritten by unjudged warm-up 200 OK"
            );

            // 3. Defense-in-depth on `answered_from_store` for 304: if a stale
            //    conditional request is in flight and `no_cache_store` is armed
            //    before its 304 arrives, `caching.revalidated()` MUST be
            //    suppressed so the unjudged 304 never freshens ResponseCache.
            let stale_304_url = "https://site.test/sw-stale-304.js";
            let stale_304_req =
                CacheRequest::new("GET", &stale_304_url.parse().unwrap(), &[], Bytes::new());
            plain_caching
                .store(
                    &stale_304_req,
                    &ResponseHead {
                        status: 200,
                        headers: vec![
                            ("content-type".to_owned(), "application/javascript".to_owned()),
                            ("cache-control".to_owned(), "public, max-age=0".to_owned()),
                            ("etag".to_owned(), "\"v1\"".to_owned()),
                        ],
                    },
                    Bytes::from_static(b"stale-304-v1"),
                )
                .await;
            let held_304 = Held {
                paused: send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_subresource_params("r-b2-304", "n-b2-304", stale_304_url, "Other"),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_304 = plain_continue(held_304.paused.id().clone());
            let (served, ()) = tokio::join!(
                plain_worker_ctx.served_from_cache(&held_304, &mut cmd_304),
                answer_cookies(&mut worker_played),
            );
            assert!(!served.unwrap());
            assert!(cmd_304.intercept_response);

            let guard_304 = plain_session.suppress_cache_stores();
            let paused_304_resp = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_response_params(
                    "r-b2-304",
                    "n-b2-304",
                    replay::FRAME,
                    stale_304_url,
                    304,
                    &[
                        ("cache-control", "public, max-age=3600"),
                        ("etag", "\"v1\""),
                    ],
                ),
            )
            .await;
            let mut method_seen = String::new();
            tokio::join!(plain_worker_ctx.responded(&paused_304_resp), async {
                let cmd = worker_played.command().await;
                method_seen = cmd["method"].as_str().unwrap_or_default().to_owned();
                assert!(worker_played.send(&[answer(&cmd, json!({}))]).await);
            });
            drop(guard_304);
            assert_eq!(
                method_seen, "Fetch.continueResponse",
                "suppressed 304 must not revalidate and fulfill from cache"
            );
            assert!(
                matches!(
                    cache
                        .lookup(&partition, &stale_304_req, live.run.identity.clock().wall())
                        .await,
                    Lookup::Stale(_)
                ),
                "suppressed 304 must not freshen stale entry in ResponseCache"
            );

            // 4. Snapshot before `.await`: a worker request entering
            //    `served_from_cache` while `no_cache_store` is armed stays
            //    suppressed even if the guard drops while awaiting cookies.
            let mid_guard = plain_session.suppress_cache_stores();
            let held_mid = Held {
                paused: send_paused(
                    &worker_cdp,
                    &mut worker_played,
                    paused_subresource_params(
                        "r-b2-mid",
                        "n-b2-mid",
                        "https://site.test/sw-mid-await.js",
                        "Other",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: false,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut cmd_mid = plain_continue(held_mid.paused.id().clone());
            let (served, ()) = tokio::join!(
                plain_worker_ctx.served_from_cache(&held_mid, &mut cmd_mid),
                async {
                    let cmd = worker_played.command().await;
                    assert_eq!(cmd["method"], "Network.getCookies");
                    drop(mid_guard);
                    assert!(
                        worker_played
                            .send(&[answer(&cmd, json!({ "cookies": [] }))])
                            .await
                    );
                }
            );
            assert!(!served.unwrap());
            assert!(
                !cmd_mid.intercept_response,
                "request started while guard was armed must stay suppressed if guard drops mid-await"
            );
            assert!(super::in_flight::tests::storing_is_empty(
                &plain_worker_ctx.in_flight
            ));
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut worker_conn => panic!("worker connection ended before test"),
        }
        cache_owner.stop().await;
        drop((worker_cdp, worker_driver, live));
        tokio::join!(engine, worker_conn);
    });
}

#[test]
fn dispatch_paused_snapshots_no_cache_store_before_answering_and_step_five() {
    use goodfetch_engine::response_cache::{
        CacheRequest, Capture, Lookup, Partition, ResponseCache, ResponseSource,
    };
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::response_cache::CacheMode;

    runtime().block_on(async {
        async fn answer_cookies_and_continue(played: &mut Played) -> Value {
            let cookies_cmd = played.command().await;
            assert_eq!(cookies_cmd["method"], "Network.getCookies");
            assert!(
                played
                    .send(&[answer(&cookies_cmd, json!({ "cookies": [] }))])
                    .await
            );
            let cont = played.command().await;
            assert_eq!(cont["method"], "Fetch.continueRequest");
            assert!(played.send(&[answer(&cont, json!({}))]).await);
            cont
        }

        async fn answer_body_and_continue_response(played: &mut Played, body: &[u8]) {
            let get_body = played.command().await;
            assert_eq!(get_body["method"], "Fetch.getResponseBody");
            assert!(
                played
                    .send(&[answer(
                        &get_body,
                        json!({
                            "body": BASE64.encode(body),
                            "base64Encoded": true,
                        }),
                    )])
                    .await
            );
            ack_command(played, "Fetch.continueResponse").await;
        }

        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let cache_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let cache = ResponseCache::of(
            env.home().join("cache-r5-b3-dispatch"),
            None,
            Arc::clone(&cache_owner),
            goodfetch_counted_work::CountedWork::default(),
        );
        let partition = Partition {
            person: "test".to_owned(),
            ..Partition::default()
        };
        let fixture = WarmUpWorkerFixture::new(&live);
        let (worker_driver, mut worker_played, mut worker_conn) = played_page();
        let worker_cdp = CdpPage::of(&worker_driver);

        let run_case = async {
            // 1. Plain CacheMode::Revalidate: `dispatch_paused` queues
            //    `context.intercept(paused)` in `Answering` while
            //    `NoCacheStoreGuard` is armed, then the guard drops BEFORE
            //    `answering.drain()` polls `intercept` (and before Step 5).
            //    The queued warm-up SW request must stay suppressed: no
            //    `interceptResponse: true`, no `storing` entry.
            let plain_caching = Caching::of(
                ResponseSource::of(&cache, CacheMode::Revalidate),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            )
            .expect("revalidate caching enabled");
            let (plain_session, plain_worker_ctx) =
                fixture.worker_context("s-r5-b3-plain", Arc::clone(&plain_caching), &worker_driver);
            let mut answering = super::Answering::new(live.run.identity.clone());

            let plain_guard = plain_session.suppress_cache_stores();
            let queued_req = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_subresource_params(
                    "r-r5-b3-plain",
                    "n-r5-b3-plain",
                    "https://site.test/sw-r5-b3-plain.js",
                    "Other",
                ),
            )
            .await;
            plain_worker_ctx.dispatch_paused(queued_req, &mut answering);
            // Drop guard BEFORE `answering` ever polls `intercept`!
            drop(plain_guard);
            let ((), plain_cont) = tokio::join!(
                answering.drain(),
                answer_cookies_and_continue(&mut worker_played),
            );
            assert_ne!(
                plain_cont["params"]["interceptResponse"],
                json!(true),
                "warm-up SW request queued in dispatch_paused must stay suppressed after guard drops"
            );
            assert!(super::in_flight::tests::storing_is_empty(
                &plain_worker_ctx.in_flight
            ));

            // 1b. Pre-seeded stale entry with the same dispatch_paused -> drop
            //     -> drain ordering: must not inject conditional headers or
            //     intercept response, and must leave the stale entry untouched.
            let stale_url = "https://site.test/sw-r5-b3-stale.js";
            let stale_req =
                CacheRequest::new("GET", &stale_url.parse().unwrap(), &[], Bytes::new());
            plain_caching
                .store(
                    &stale_req,
                    &ResponseHead {
                        status: 200,
                        headers: vec![
                            ("content-type".to_owned(), "application/javascript".to_owned()),
                            ("cache-control".to_owned(), "public, max-age=0".to_owned()),
                            ("etag".to_owned(), "\"stale-v1\"".to_owned()),
                        ],
                    },
                    Bytes::from_static(b"stale-v1"),
                )
                .await;
            let stale_guard = plain_session.suppress_cache_stores();
            let queued_stale = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_subresource_params("r-r5-b3-stale", "n-r5-b3-stale", stale_url, "Other"),
            )
            .await;
            plain_worker_ctx.dispatch_paused(queued_stale, &mut answering);
            drop(stale_guard);
            let ((), stale_cont) = tokio::join!(
                answering.drain(),
                answer_cookies_and_continue(&mut worker_played),
            );
            assert_ne!(
                stale_cont["params"]["interceptResponse"],
                json!(true),
                "stale SW request queued during suppression must not intercept response after guard drops"
            );
            assert!(
                stale_cont["params"]["headers"].is_null(),
                "stale SW request queued during suppression must not inject conditional headers"
            );
            assert!(super::in_flight::tests::storing_is_empty(
                &plain_worker_ctx.in_flight
            ));

            // 2. Recording + CacheMode::Revalidate: `dispatch_paused` queues
            //    while guard is armed, guard drops BEFORE `answering.drain()`,
            //    then 200 OK arrives -> must record into Response recording
            //    AND must NOT write into ResponseCache.
            let captured = Arc::new(WarmUpRecordedUrls::default());
            let rec_caching = Caching::of(
                ResponseSource::of(&cache, CacheMode::Revalidate)
                    .capturing(Arc::clone(&captured) as Arc<dyn Capture>),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            )
            .expect("recording + revalidate caching enabled");
            let (rec_session, rec_worker_ctx) =
                fixture.worker_context("s-r5-b3-rec", rec_caching, &worker_driver);
            let rec_url = "https://site.test/sw-r5-b3-rec.js";
            let rec_guard = rec_session.suppress_cache_stores();
            let recording_paused = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_subresource_params("r-r5-b3-rec", "n-r5-b3-rec", rec_url, "Fetch"),
            )
            .await;
            rec_worker_ctx.dispatch_paused(recording_paused, &mut answering);
            drop(rec_guard);
            let ((), rec_cont) = tokio::join!(
                answering.drain(),
                answer_cookies_and_continue(&mut worker_played),
            );
            assert_eq!(
                rec_cont["params"]["interceptResponse"],
                json!(true),
                "recording mode must still intercept response"
            );
            let paused_rec_resp = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_response_params(
                    "r-r5-b3-rec",
                    "n-r5-b3-rec",
                    replay::FRAME,
                    rec_url,
                    200,
                    &[
                        ("content-type", "text/plain"),
                        ("cache-control", "public, max-age=3600"),
                    ],
                ),
            )
            .await;
            rec_worker_ctx.dispatch_paused(paused_rec_resp, &mut answering);
            tokio::join!(
                answering.drain(),
                answer_body_and_continue_response(&mut worker_played, b"r5-b3-rec-body"),
            );
            assert_eq!(
                lock(&captured.0).clone(),
                vec![(rec_url.to_owned(), b"r5-b3-rec-body".to_vec())],
                "recording must still capture queued warm-up SW response"
            );
            let rec_check = CacheRequest::new("GET", &rec_url.parse().unwrap(), &[], Bytes::new());
            assert!(
                matches!(
                    cache
                        .lookup(&partition, &rec_check, live.run.identity.clock().wall())
                        .await,
                    Lookup::Miss
                ),
                "queued warm-up SW response must not write into ResponseCache after guard drops"
            );

            // 3. Control: a request dispatched AFTER `NoCacheStoreGuard` drops
            //    MUST still intercept and store into ResponseCache normally.
            let post_url = "https://site.test/sw-r5-b3-post.js";
            let post_req = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_subresource_params("r-r5-b3-post", "n-r5-b3-post", post_url, "Other"),
            )
            .await;
            plain_worker_ctx.dispatch_paused(post_req, &mut answering);
            let ((), post_cont) = tokio::join!(
                answering.drain(),
                answer_cookies_and_continue(&mut worker_played),
            );
            assert_eq!(post_cont["params"]["interceptResponse"], json!(true));
            let post_resp = send_paused(
                &worker_cdp,
                &mut worker_played,
                paused_response_params(
                    "r-r5-b3-post",
                    "n-r5-b3-post",
                    replay::FRAME,
                    post_url,
                    200,
                    &[
                        ("content-type", "application/javascript"),
                        ("cache-control", "public, max-age=3600"),
                    ],
                ),
            )
            .await;
            plain_worker_ctx.dispatch_paused(post_resp, &mut answering);
            tokio::join!(
                answering.drain(),
                answer_body_and_continue_response(&mut worker_played, b"post-warm-body"),
            );
            let post_check =
                CacheRequest::new("GET", &post_url.parse().unwrap(), &[], Bytes::new());
            assert!(
                matches!(
                    cache
                        .lookup(&partition, &post_check, live.run.identity.clock().wall())
                        .await,
                    Lookup::Fresh(_)
                ),
                "post-warm-up SW response must store normally into ResponseCache"
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut worker_conn => panic!("worker connection ended before test"),
        }
        cache_owner.stop().await;
        drop((worker_cdp, worker_driver, live));
        tokio::join!(engine, worker_conn);
    });
}

/// Cached/replayed main-frame navigations (`serve_with_observation` with
/// `held.navigation == true`) clear the previous document's
/// `document_list_blocks` while leaving `lists_blocked` monotonic, whereas
/// cached subresources (`held.navigation == false`) preserve the current
/// document's marks (Blocker #5; ADR 0047, ticket #1065).
#[test]
fn cached_main_frame_navigation_clears_document_list_blocks_while_subresource_keeps_them() {
    use goodfetch_clean_up_rules::list::List;

    with_harness(Map::new(), false, false, |mut h| async move {
        let head = ResponseHead {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/html".to_owned())],
        };

        h.context.state.blocked_by_lists_with_origin(
            "https://tracker.test/old.js",
            List::Trackers,
            &crate::interception::ListBlockOrigin::default(),
        );
        assert_eq!(h.context.state.document_list_blocks(None).len(), 1);
        assert_eq!(
            h.context
                .state
                .lists_blocked
                .load(crate::sync::Ordering::Acquire),
            1
        );

        // Serving a cached subresource does NOT clear the document's list blocks.
        let held_subresource = Held {
            paused: h
                .paused(
                    "f-sub",
                    "n-sub",
                    replay::FRAME,
                    "https://site.test/sub.js",
                    200,
                    &[],
                )
                .await,
            overrides: Overrides::default(),
            navigation: false,
            own_fetch: false,
            no_cache_store: false,
        };
        let (served_sub, ()) = tokio::join!(
            h.context.serve(&held_subresource, head.clone(), b"void 0;"),
            ack_command(&mut h.played, "Fetch.fulfillRequest"),
        );
        assert!(served_sub);
        assert_eq!(
            h.context.state.document_list_blocks(None).len(),
            1,
            "cached subresource must not clear the document's Filter-list-blocked marks"
        );

        // Serving a cached/replayed 200 main-frame navigation starts pending
        // tracking and clears prior document marks on commit while keeping
        // page-lifetime `lists_blocked` monotonic.
        let held_nav = Held {
            paused: h
                .paused(
                    "f-nav",
                    "n-nav",
                    replay::FRAME,
                    "https://site.test/next-page",
                    200,
                    &[],
                )
                .await,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        let (served_nav, ()) = tokio::join!(
            h.context
                .serve(&held_nav, head, b"<html><body>Next</body></html>"),
            ack_command(&mut h.played, "Fetch.fulfillRequest"),
        );
        assert!(served_nav);
        h.context
            .state
            .commit_document_list_blocks("n-nav", "https://site.test/next-page");
        assert!(
            h.context.state.document_list_blocks(None).is_empty(),
            "cached/replayed main-frame navigation must clear prior document_list_blocks on commit"
        );
        assert_eq!(
            h.context
                .state
                .lists_blocked
                .load(crate::sync::Ordering::Acquire),
            1,
            "lists_blocked must remain monotonic across cached main-frame navigations"
        );

        (h, ())
    });
}

/// Non-committing main-frame navigations (`204 No Content`, `Page.downloadWillBegin`,
/// and `Network.loadingFailed`) preserve the committed document's blocks,
/// `top_document`, `in_flight.document`, and ADR 0047 cross-origin iframe
/// `lists_off`, while a subsequent committing cached `200` navigation clears
/// prior blocks and advances `top_document` without resetting `lists_blocked`
/// (B1 + S8; ticket #1065).
#[test]
fn non_committing_204_download_and_aborted_nav_preserve_committed_document_state() {
    use goodfetch_clean_up_rules::list::List;

    goodfetch_test_support::runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-b1".to_owned()));
        let page_events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let events = cdp.paused_events(true);

        let base = page_context(&live, &driver, &page_events, cell.subscribe(), None);
        // Build a PageState with `lists_on: true` so `lists_off` exercises the
        // ADR 0047 cross-origin iframe `top_document` check.
        let state = Arc::new(PageState {
            routes: Arc::default(),
            session: Arc::clone(&base.state.session),
            own_settings: base.state.own_settings.clone(),
            failure: LeftFailure::default(),
            session_failure: Arc::clone(&base.state.session_failure),
            cosmetic: None,
            engine_requests: base.state.engine_requests.clone(),
            navigation: PendingNavigation::default(),
            navigating: None,
            files: Mutex::new(None),
            own: Mutex::new(None),
            lists_on: true,
            filter_lists_off: AtomicBool::new(false),
            lists_version: None,
            scriptlets: None,
            retrying: AtomicBool::new(false),
            navigation_cache_hit: AtomicBool::new(false),
            navigation_observations: Mutex::new(std::collections::VecDeque::new()),
            lists_blocked: AtomicU64::new(0),
            lists_blocked_watermark: AtomicU64::new(0),
            document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
            has_document_list_blocks: AtomicBool::new(false),
            reset_generation: AtomicU64::new(0),
            lists_blocked_wall: AtomicU64::new(0),
            removed_fields: StaticAtomicU16::new(0),
            learned: Arc::new(Learned::default()),
            hook_blocked: Mutex::new(Vec::new()),
            has_hook_blocks: AtomicBool::new(false),
            on_document: None,
            charset_refetch: None,
            bodies: page_events.bodies(),
            discovery: Mutex::new(None),
            caching: None,
            pending_cache: Mutex::new(None),
            wall_refetch: Mutex::new(None),
            set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
            blocks: Arc::new(crate::blocks::NoBlocks),
            fetch_wanted: AtomicBool::new(true),
            fetch_active: tokio::sync::OnceCell::from(()),
            deferred_driver: Mutex::new(None),
            deferred_frames: Mutex::new(crate::interception::DeferredFrames {
                fetch_enabled: true,
                frames: Vec::new(),
            }),
            suppress_favicon: false,
            no_cache_store: Arc::clone(&base.state.no_cache_store),
            closed: tokio_util::sync::CancellationToken::new(),
            routed: Arc::new(watch::Sender::new(0)),
        });
        let ctx = Arc::new(PageContext::new(
            driver.clone(),
            Sender::Page(cell.subscribe()),
            Arc::clone(&state),
            Answers::default(),
            base.policy.clone(),
            base.blocking.clone(),
            Refusals::default(),
            base.run.clone(),
        ));
        base.clear_on_close();
        live.run.identity.spawn(Arc::clone(&ctx).dispatch(events));

        let wait_doc = |expected: &'static str| {
            let ctx = Arc::clone(&ctx);
            async move {
                for _ in 0..200 {
                    if &*ctx.in_flight.document() == expected
                        && &*crate::interception::lock(&ctx.state.document_list_blocks)
                            .top_document()
                            == expected
                    {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
                panic!(
                    "timed out waiting for document={expected}; in_flight={}, top={}",
                    ctx.in_flight.document(),
                    crate::interception::lock(&ctx.state.document_list_blocks).top_document()
                );
            }
        };

        let run_case = async {
            // 1. Commit D1 (`L1`, `https://clean-up.test/doc`), record 1 block,
            //    and learn `clean-up.test` off.
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.frameNavigated",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frame": {
                                "id": replay::FRAME,
                                "loaderId": "L1",
                                "url": "https://clean-up.test/doc",
                                "domainAndRegistry": "clean-up.test",
                                "securityOrigin": "https://clean-up.test",
                                "mimeType": "text/html",
                                "adFrameStatus": { "adFrameType": "none" },
                                "secureContextType": "Secure",
                                "crossOriginIsolatedContextType": "NotIsolated",
                                "gatedAPIFeatures": []
                            },
                            "type": "Navigation"
                        }
                    })])
                    .await
            );
            wait_doc("https://clean-up.test/doc").await;
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/adobe-analytics.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    network_id: Some("n-d1"),
                    loader_id: Some("L1"),
                    is_main_frame: true,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );
            crate::interception::lock(&state.learned.local).insert("clean-up.test".to_owned());
            state
                .learned
                .has_local
                .store(true, crate::sync::Ordering::Release);
            assert_eq!(state.document_list_blocks(None).len(), 1);
            assert!(state.lists_off("https://clean-up-frame.test/frame", true));

            // 2. Serve cached 204 main-frame nav -> D1 stays completely intact.
            let paused_204 = PausedRequest::of(
                serde_json::from_value(paused_response_params(
                    "f-204",
                    "L-204",
                    replay::FRAME,
                    "https://other.test/noop-204",
                    204,
                    &[],
                ))
                .expect("valid paused request"),
            );
            let held_204 = Held {
                paused: paused_204,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let response_head_204 = ResponseHead {
                status: 204,
                headers: Vec::new(),
            };
            let (served_204, ()) = tokio::join!(
                ctx.serve(&held_204, response_head_204, b""),
                ack_command(&mut played, "Fetch.fulfillRequest"),
            );
            assert!(served_204);
            assert_eq!(state.document_list_blocks(None).len(), 1);
            assert_eq!(&*ctx.in_flight.document(), "https://clean-up.test/doc");
            assert_eq!(
                &*crate::interception::lock(&state.document_list_blocks).top_document(),
                "https://clean-up.test/doc"
            );
            assert!(state.lists_off("https://clean-up-frame.test/frame", true));

            // 3. Pending nav L2 turned into download via `Page.downloadWillBegin`
            //    restores `in_flight.document` and keeps D1 intact.
            ctx.in_flight.set_document("https://other.test/report.bin");
            state.begin_navigation_list_blocks("https://other.test/report.bin", Some("L2"));
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.downloadWillBegin",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "guid": "dl-1",
                            "url": "https://other.test/report.bin",
                            "suggestedFilename": "report.bin"
                        }
                    })])
                    .await
            );
            wait_doc("https://clean-up.test/doc").await;
            assert_eq!(state.document_list_blocks(None).len(), 1);
            assert!(state.lists_off("https://clean-up-frame.test/frame", true));

            // 4. Pending nav L2b aborted via `Network.loadingFailed(Document)`
            //    restores `in_flight.document` and keeps D1 intact.
            ctx.in_flight.set_document("https://other.test/aborted");
            state.begin_navigation_list_blocks("https://other.test/aborted", Some("L2b"));
            assert!(
                played
                    .send(&[json!({
                        "method": "Network.loadingFailed",
                        "sessionId": replay::SESSION,
                        "params": {
                            "requestId": "L2b",
                            "timestamp": 2.0,
                            "type": "Document",
                            "errorText": "net::ERR_ABORTED"
                        }
                    })])
                    .await
            );
            wait_doc("https://clean-up.test/doc").await;
            assert_eq!(state.document_list_blocks(None).len(), 1);
            assert!(state.lists_off("https://clean-up-frame.test/frame", true));

            // 5. Serve cached 200 main-frame nav L3 + `Page.frameNavigated(L3)`
            //    clears D1's blocks and advances top_document while keeping
            //    `lists_blocked` monotonic.
            let paused_200 = PausedRequest::of(
                serde_json::from_value(paused_response_params(
                    "f-200",
                    "L3",
                    replay::FRAME,
                    "https://other.test/next-page",
                    200,
                    &[("content-type", "text/html")],
                ))
                .expect("valid paused request"),
            );
            let held_200 = Held {
                paused: paused_200,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let response_head_200 = ResponseHead {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/html".to_owned())],
            };
            let (served_200, ()) = tokio::join!(
                ctx.serve(
                    &held_200,
                    response_head_200,
                    b"<html><body>Next</body></html>"
                ),
                ack_command(&mut played, "Fetch.fulfillRequest"),
            );
            assert!(served_200);
            // Still committed to D1 until FrameNavigated commits L3.
            assert_eq!(state.document_list_blocks(None).len(), 1);
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.frameNavigated",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frame": {
                                "id": replay::FRAME,
                                "loaderId": "L3",
                                "url": "https://other.test/next-page",
                                "domainAndRegistry": "other.test",
                                "securityOrigin": "https://other.test",
                                "mimeType": "text/html",
                                "adFrameStatus": { "adFrameType": "none" },
                                "secureContextType": "Secure",
                                "crossOriginIsolatedContextType": "NotIsolated",
                                "gatedAPIFeatures": []
                            },
                            "type": "Navigation"
                        }
                    })])
                    .await
            );
            wait_doc("https://other.test/next-page").await;
            assert_eq!(state.document_list_blocks(None), Vec::new());
            assert!(!state.lists_off("https://clean-up-frame.test/frame", true));
            assert_eq!(state.lists_blocked.load(crate::sync::Ordering::Acquire), 1);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(played);
        drop(ctx);
        drop(base);
        drop(page_events);
        drop(driver);
        drop(live);
        tokio::join!(engine, connection);
    });
}

fn assert_redirect_hop2_restored_d1(ctx: &PageContext, state: &PageState, loader_id: &str) {
    assert_eq!(
        &*ctx.page_document(),
        "https://clean-up.test/doc",
        "in_flight.document must be restored to D1 after {loader_id}"
    );
    assert_eq!(
        state.cancel_pending_navigation_list_blocks(Some(loader_id)),
        super::CancelOutcome::NotMatched,
        "pending navigation {loader_id} must already be cleared"
    );
    assert_eq!(
        state.document_list_blocks(None).len(),
        1,
        "D1's committed block must remain intact after {loader_id}"
    );
    assert!(
        !state.lists_off(&ctx.page_document(), true),
        "D1's no-referrer subresources must not inherit other.test's lists_off after {loader_id}"
    );
}

async fn assert_route_fulfill_restores_d1(
    ctx: &PageContext,
    state: &PageState,
    played: &mut Played,
    route_id: &RouteId,
    loader: &str,
    status: u16,
) {
    ctx.in_flight.set_document("https://other.test/redir");
    state.begin_navigation_list_blocks("https://other.test/redir", Some(loader));
    assert!(state.lists_off(&ctx.in_flight.document(), true));
    let req = PausedRequest::of(
        serde_json::from_value(paused_request_params(
            &format!("req-{loader}"),
            loader,
            "https://other.test/noop",
        ))
        .expect("valid paused request"),
    );
    let mut held = Held {
        paused: req,
        overrides: Overrides::default(),
        navigation: true,
        own_fetch: false,
        no_cache_store: false,
    };
    let mut route_stage = Stage::Unanswered;
    let ((reply, _), ()) = tokio::join!(
        ctx.act(
            &mut held,
            route_id,
            &mut route_stage,
            Answer::Fulfill(super::Fulfillment {
                status,
                headers: std::collections::BTreeMap::new(),
                body: String::new(),
            }),
        ),
        ack_command(played, "Fetch.fulfillRequest"),
    );
    assert!(reply.is_ok(), "route.fulfill({status}) failed: {reply:?}");
    assert_redirect_hop2_restored_d1(ctx, state, loader);
}

async fn assert_cached_serve_restores_d1(
    ctx: &PageContext,
    state: &PageState,
    played: &mut Played,
    loader: &str,
    status: u16,
) {
    ctx.in_flight.set_document("https://other.test/redir");
    state.begin_navigation_list_blocks("https://other.test/redir", Some(loader));
    let paused = PausedRequest::of(
        serde_json::from_value(paused_request_params(
            &format!("req-{loader}"),
            loader,
            "https://other.test/noop-cached",
        ))
        .expect("valid paused request"),
    );
    let held = Held {
        paused,
        overrides: Overrides::default(),
        navigation: true,
        own_fetch: false,
        no_cache_store: false,
    };
    let response_head = ResponseHead {
        status,
        headers: Vec::new(),
    };
    let (served, ()) = tokio::join!(
        ctx.serve(&held, response_head, b""),
        ack_command(played, "Fetch.fulfillRequest"),
    );
    assert!(served, "serve({status}) must succeed");
    assert_redirect_hop2_restored_d1(ctx, state, loader);
}

/// Regression for #1065 R3 Blocker B3: when Redirect Hop 1 sets `pending(L2)`
/// and `in_flight.document` to a learned-off host (`other.test/redir`) and Hop 2
/// terminates without committing (`route.fulfill(204/205)` in `Stage::Unanswered`,
/// Response cache/recording `serve` `204`/`205`, `route.abort` in
/// `Stage::Unanswered`, or `send_on` returning `Err`), `pending(L2)` is cancelled
/// and `in_flight.document` is restored synchronously to the committed document
/// `D1`, so `D1`'s no-referrer subresources do not inherit `other.test`'s
/// `lists_off == true`.
#[test]
fn redirect_hop2_204_205_abort_and_send_on_err_cancel_pending_and_restore_document() {
    use goodfetch_clean_up_rules::list::List;
    use goodfetch_protocol::page::route::AbortReason;

    goodfetch_test_support::runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-b3".to_owned()));
        let page_events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let events = cdp.paused_events(true);

        let base = page_context(&live, &driver, &page_events, cell.subscribe(), None);
        let state = Arc::new(PageState {
            routes: Arc::default(),
            session: Arc::clone(&base.state.session),
            own_settings: base.state.own_settings.clone(),
            failure: LeftFailure::default(),
            session_failure: Arc::clone(&base.state.session_failure),
            cosmetic: None,
            engine_requests: base.state.engine_requests.clone(),
            navigation: PendingNavigation::default(),
            navigating: None,
            files: Mutex::new(None),
            own: Mutex::new(None),
            lists_on: true,
            filter_lists_off: AtomicBool::new(false),
            lists_version: None,
            scriptlets: None,
            retrying: AtomicBool::new(false),
            navigation_cache_hit: AtomicBool::new(false),
            navigation_observations: Mutex::new(std::collections::VecDeque::new()),
            lists_blocked: AtomicU64::new(0),
            lists_blocked_watermark: AtomicU64::new(0),
            document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
            has_document_list_blocks: AtomicBool::new(false),
            reset_generation: AtomicU64::new(0),
            lists_blocked_wall: AtomicU64::new(0),
            removed_fields: StaticAtomicU16::new(0),
            learned: Arc::new(Learned::default()),
            hook_blocked: Mutex::new(Vec::new()),
            has_hook_blocks: AtomicBool::new(false),
            on_document: None,
            charset_refetch: None,
            bodies: page_events.bodies(),
            discovery: Mutex::new(None),
            caching: None,
            pending_cache: Mutex::new(None),
            wall_refetch: Mutex::new(None),
            set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
            blocks: Arc::new(crate::blocks::NoBlocks),
            fetch_wanted: AtomicBool::new(true),
            fetch_active: tokio::sync::OnceCell::from(()),
            deferred_driver: Mutex::new(None),
            deferred_frames: Mutex::new(crate::interception::DeferredFrames {
                fetch_enabled: true,
                frames: Vec::new(),
            }),
            suppress_favicon: false,
            no_cache_store: Arc::clone(&base.state.no_cache_store),
            closed: tokio_util::sync::CancellationToken::new(),
            routed: Arc::new(watch::Sender::new(0)),
        });
        let ctx = Arc::new(PageContext::new(
            driver.clone(),
            Sender::Page(cell.subscribe()),
            Arc::clone(&state),
            Answers::default(),
            base.policy.clone(),
            base.blocking.clone(),
            Refusals::default(),
            base.run.clone(),
        ));
        base.clear_on_close();
        live.run.identity.spawn(Arc::clone(&ctx).dispatch(events));

        let wait_doc = |expected: &'static str| {
            let ctx = Arc::clone(&ctx);
            async move {
                for _ in 0..200 {
                    if &*ctx.in_flight.document() == expected
                        && &*crate::interception::lock(&ctx.state.document_list_blocks)
                            .top_document()
                            == expected
                    {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
                panic!(
                    "timed out waiting for document={expected}; in_flight={}, top={}",
                    ctx.in_flight.document(),
                    crate::interception::lock(&ctx.state.document_list_blocks).top_document()
                );
            }
        };

        let run_case = async {
            // 1. Commit D1 (`L1`, `https://clean-up.test/doc`, NOT learned off),
            //    record 1 block on D1, and learn `other.test` off.
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.frameNavigated",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frame": {
                                "id": replay::FRAME,
                                "loaderId": "L1",
                                "url": "https://clean-up.test/doc",
                                "domainAndRegistry": "clean-up.test",
                                "securityOrigin": "https://clean-up.test",
                                "mimeType": "text/html",
                                "adFrameStatus": { "adFrameType": "none" },
                                "secureContextType": "Secure",
                                "crossOriginIsolatedContextType": "NotIsolated",
                                "gatedAPIFeatures": []
                            },
                            "type": "Navigation"
                        }
                    })])
                    .await
            );
            wait_doc("https://clean-up.test/doc").await;
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/adobe-analytics.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    network_id: Some("n-d1"),
                    loader_id: Some("L1"),
                    is_main_frame: true,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );
            crate::interception::lock(&state.learned.local).insert("other.test".to_owned());
            state
                .learned
                .has_local
                .store(true, crate::sync::Ordering::Release);
            assert!(!state.lists_off(&ctx.in_flight.document(), true));

            let route_id = RouteId("route-b3".to_owned());

            // 2. Hop 1 sets pending + in_flight.document = other.test/redir;
            //    Hop 2 route.fulfill(204/205) in Stage::Unanswered restores D1.
            assert_route_fulfill_restores_d1(
                &ctx,
                &state,
                &mut played,
                &route_id,
                "L2-route-204",
                204,
            )
            .await;
            assert_route_fulfill_restores_d1(
                &ctx,
                &state,
                &mut played,
                &route_id,
                "L2-route-205",
                205,
            )
            .await;

            // 3. Hop 1 sets pending + in_flight.document = other.test/redir;
            //    Hop 2 served from cache/recording with 204/205 restores D1.
            assert_cached_serve_restores_d1(&ctx, &state, &mut played, "L2-cache-204", 204).await;
            assert_cached_serve_restores_d1(&ctx, &state, &mut played, "L2-cache-205", 205).await;

            // 4. Hop 1 sets pending(L2c) + in_flight.document = other.test/redir;
            //    Hop 2 route.abort() in Stage::Unanswered restores D1 synchronously.
            ctx.in_flight.set_document("https://other.test/redir");
            state.begin_navigation_list_blocks("https://other.test/redir", Some("L2-abort"));
            let abort_req = PausedRequest::of(
                serde_json::from_value(paused_request_params(
                    "req-abort",
                    "L2-abort",
                    "https://other.test/aborted-hop2",
                ))
                .expect("valid paused request"),
            );
            let mut abort_held = Held {
                paused: abort_req,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut abort_stage = Stage::Unanswered;
            let ((abort_reply, _), ()) = tokio::join!(
                ctx.act(
                    &mut abort_held,
                    &route_id,
                    &mut abort_stage,
                    Answer::Abort(AbortReason::Aborted),
                ),
                ack_command(&mut played, "Fetch.failRequest"),
            );
            assert!(abort_reply.is_ok(), "route.abort failed: {abort_reply:?}");
            assert_redirect_hop2_restored_d1(&ctx, &state, "L2-abort");

            // 5. Hop 1 sets pending(L2d) + in_flight.document = other.test/redir;
            //    Hop 2 refused by egress policy in send_on restores D1 synchronously.
            ctx.in_flight.set_document("https://other.test/redir");
            state.begin_navigation_list_blocks("https://other.test/redir", Some("L2-err"));
            let err_req = PausedRequest::of(
                serde_json::from_value(paused_request_params(
                    "req-err",
                    "L2-err",
                    "file:///etc/passwd",
                ))
                .expect("valid paused request"),
            );
            let err_held = Held {
                paused: err_req,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let (send_outcome, ()) = tokio::join!(
                ctx.send_on(&err_held, false),
                ack_command(&mut played, "Fetch.failRequest"),
            );
            assert!(
                send_outcome.is_err(),
                "file:// hop2 must be refused by send_on"
            );
            assert_redirect_hop2_restored_d1(&ctx, &state, "L2-err");
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(played);
        drop(ctx);
        drop(base);
        drop(page_events);
        drop(driver);
        drop(live);
        tokio::join!(engine, connection);
    });
}

fn frame_navigated_event(
    frame_id: &str,
    parent_id: Option<&str>,
    loader_id: &str,
    url: &str,
) -> Value {
    let mut frame = json!({
        "id": frame_id,
        "loaderId": loader_id,
        "url": url,
        "domainAndRegistry": "clean-up.test",
        "securityOrigin": "https://clean-up.test",
        "mimeType": "text/html",
        "adFrameStatus": { "adFrameType": "none" },
        "secureContextType": "Secure",
        "crossOriginIsolatedContextType": "NotIsolated",
        "gatedAPIFeatures": []
    });
    if let Some(parent) = parent_id {
        frame["parentId"] = json!(parent);
    }
    json!({
        "method": "Page.frameNavigated",
        "sessionId": replay::SESSION,
        "params": {
            "frame": frame,
            "type": "Navigation"
        }
    })
}

fn navigated_within_document_event(frame_id: &str, url: &str) -> Value {
    json!({
        "method": "Page.navigatedWithinDocument",
        "sessionId": replay::SESSION,
        "params": {
            "frameId": frame_id,
            "url": url,
            "navigationType": "historyApi"
        }
    })
}

fn lists_on_page_state(base: &PageContext, page_events: &PageEvents) -> Arc<PageState> {
    Arc::new(PageState {
        routes: Arc::default(),
        session: Arc::clone(&base.state.session),
        own_settings: base.state.own_settings.clone(),
        failure: LeftFailure::default(),
        session_failure: Arc::clone(&base.state.session_failure),
        cosmetic: None,
        engine_requests: base.state.engine_requests.clone(),
        navigation: PendingNavigation::default(),
        navigating: None,
        files: Mutex::new(None),
        own: Mutex::new(None),
        lists_on: true,
        filter_lists_off: AtomicBool::new(false),
        lists_version: None,
        scriptlets: None,
        retrying: AtomicBool::new(false),
        navigation_cache_hit: AtomicBool::new(false),
        navigation_observations: Mutex::new(std::collections::VecDeque::new()),
        lists_blocked: AtomicU64::new(0),
        lists_blocked_watermark: AtomicU64::new(0),
        document_list_blocks: Mutex::new(crate::interception::DocumentListBlocks::new()),
        has_document_list_blocks: AtomicBool::new(false),
        reset_generation: AtomicU64::new(0),
        lists_blocked_wall: AtomicU64::new(0),
        removed_fields: StaticAtomicU16::new(0),
        learned: Arc::new(Learned::default()),
        hook_blocked: Mutex::new(Vec::new()),
        has_hook_blocks: AtomicBool::new(false),
        on_document: None,
        charset_refetch: None,
        bodies: page_events.bodies(),
        discovery: Mutex::new(None),
        caching: None,
        pending_cache: Mutex::new(None),
        wall_refetch: Mutex::new(None),
        set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
        blocks: Arc::new(crate::blocks::NoBlocks),
        fetch_wanted: AtomicBool::new(true),
        fetch_active: tokio::sync::OnceCell::from(()),
        deferred_driver: Mutex::new(None),
        deferred_frames: Mutex::new(crate::interception::DeferredFrames {
            fetch_enabled: true,
            frames: Vec::new(),
        }),
        suppress_favicon: false,
        no_cache_store: Arc::clone(&base.state.no_cache_store),
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    })
}

async fn wait_page_document(ctx: &PageContext, expected: &str) {
    for _ in 0..200 {
        if &*ctx.page_document() == expected {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!(
        "timed out waiting for page_document={expected:?}, actual={:?}",
        ctx.page_document()
    );
}

async fn assert_parked_fulfill_restores_empty(
    ctx: &PageContext,
    state: &PageState,
    played: &mut Played,
    route_id: &RouteId,
    status: u16,
) {
    let loader = format!("L-parked-{status}");
    ctx.set_page_document("https://learned.test/parked-noop");
    state.begin_navigation_list_blocks("https://learned.test/parked-noop", Some(&loader));
    let req = PausedRequest::of(
        serde_json::from_value(paused_request_params(
            &format!("req-{loader}"),
            &loader,
            "https://learned.test/parked-noop",
        ))
        .expect("valid paused request"),
    );
    let mut held = Held {
        paused: req,
        overrides: Overrides::default(),
        navigation: true,
        own_fetch: false,
        no_cache_store: false,
    };
    let mut route_stage = Stage::Unanswered;
    let ((reply, _), ()) = tokio::join!(
        ctx.act(
            &mut held,
            route_id,
            &mut route_stage,
            Answer::Fulfill(super::Fulfillment {
                status,
                headers: std::collections::BTreeMap::new(),
                body: String::new(),
            }),
        ),
        ack_command(played, "Fetch.fulfillRequest"),
    );
    assert!(reply.is_ok());
    assert_eq!(&*ctx.page_document(), "");
}

/// Regression for #1065 R4 B4 + S7:
/// - `replace_request()` under `SparePageMode::Live` immediately invalidates
///   `page_document()` to `""` so Request-1's learned-off URL cannot leak;
/// - parked `Page.navigatedWithinDocument` is ignored and never overwrites
///   `page_document()`;
/// - `204`, `205`, `DownloadWillBegin`, `LoadingFailed`, and `route.abort` on
///   both `FreshInitial` and `ParkedAfterReset` restore `page_document()` to `""`;
/// - `pushState` while `pending` is active does not clobber `page_document()`
///   before `loading_failed`, and restores to the updated `pushState` URL on cancel.
#[test]
fn replace_request_clears_page_document_ignores_parked_pushstate_and_restores_empty_on_cancel() {
    use goodfetch_protocol::page::route::AbortReason;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-b4-s7".to_owned()));
        let page_events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let events = cdp.paused_events(true);

        let base = page_context(&live, &driver, &page_events, cell.subscribe(), None);
        let state = lists_on_page_state(&base, &page_events);
        let session = crate::interception::tests::session_side();
        let page_interception = crate::interception::PageInterception::joined(
            &cell.subscribe(),
            &session.pending,
            &state,
        );
        let ctx = Arc::new(PageContext::new(
            driver.clone(),
            Sender::Page(cell.subscribe()),
            Arc::clone(&state),
            Answers::default(),
            base.policy.clone(),
            base.blocking.clone(),
            Refusals::default(),
            base.run.clone(),
        ));
        base.clear_on_close();
        live.run.identity.spawn(Arc::clone(&ctx).dispatch(events));

        let run_case = async {
            let route_id = RouteId("route-b4-s7".to_owned());
            crate::interception::lock(&state.learned.local).insert("learned.test".to_owned());
            state
                .learned
                .has_local
                .store(true, crate::sync::Ordering::Release);

            // 1. FreshInitial: 204 and DownloadWillBegin restore page_document() to "".
            ctx.set_page_document("https://learned.test/init-204");
            state.begin_navigation_list_blocks("https://learned.test/init-204", Some("L-init-204"));
            ctx.cancel_pending_navigation(Some("L-init-204"));
            assert_eq!(&*ctx.page_document(), "");

            ctx.set_page_document("https://learned.test/init-dl");
            state.begin_navigation_list_blocks("https://learned.test/init-dl", Some("L-init-dl"));
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.downloadWillBegin",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "guid": "dl-init",
                            "url": "https://learned.test/init-dl",
                            "suggestedFilename": "a.bin"
                        }
                    })])
                    .await
            );
            wait_page_document(&ctx, "").await;

            // 2. Commit D1 on learned.test, then replace_request() (SparePageMode::Live).
            assert!(
                played
                    .send(&[frame_navigated_event(
                        replay::FRAME,
                        None,
                        "L1",
                        "https://learned.test/doc1"
                    )])
                    .await
            );
            wait_page_document(&ctx, "https://learned.test/doc1").await;

            page_interception.replace_request();
            assert_eq!(
                &*ctx.page_document(),
                "",
                "replace_request() must invalidate Request-1 page_document() immediately"
            );
            assert!(
                !state.lists_off(&ctx.page_document(), true),
                "stale Request-1 learned-off URL must not leak into Request-2"
            );

            // Parked NavigatedWithinDocument must NOT overwrite page_document().
            assert!(
                played
                    .send(&[navigated_within_document_event(
                        replay::FRAME,
                        "https://learned.test/doc1#spa"
                    )])
                    .await
            );
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.downloadWillBegin",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "guid": "dl-unmatched",
                            "url": "https://unmatched.test/x",
                            "suggestedFilename": "x.bin"
                        }
                    })])
                    .await
            );
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                &*ctx.page_document(),
                "",
                "parked NavigatedWithinDocument must not leak Request-1 URL"
            );

            // 3. ParkedAfterReset: 204, 205, DownloadWillBegin, LoadingFailed,
            //    and route.abort all restore page_document() to "".
            assert_parked_fulfill_restores_empty(&ctx, &state, &mut played, &route_id, 204).await;
            assert_parked_fulfill_restores_empty(&ctx, &state, &mut played, &route_id, 205).await;

            ctx.set_page_document("https://learned.test/parked-dl");
            state.begin_navigation_list_blocks(
                "https://learned.test/parked-dl",
                Some("L-parked-dl"),
            );
            assert!(
                played
                    .send(&[json!({
                        "method": "Page.downloadWillBegin",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "guid": "dl-parked",
                            "url": "https://learned.test/parked-dl",
                            "suggestedFilename": "p.bin"
                        }
                    })])
                    .await
            );
            wait_page_document(&ctx, "").await;

            ctx.set_page_document("https://learned.test/parked-fail");
            state.begin_navigation_list_blocks(
                "https://learned.test/parked-fail",
                Some("L-parked-fail"),
            );
            assert!(
                played
                    .send(&[json!({
                        "method": "Network.loadingFailed",
                        "sessionId": replay::SESSION,
                        "params": {
                            "requestId": "L-parked-fail",
                            "timestamp": 1.0,
                            "type": "Document",
                            "errorText": "net::ERR_ABORTED"
                        }
                    })])
                    .await
            );
            wait_page_document(&ctx, "").await;

            ctx.set_page_document("https://learned.test/parked-abort");
            state.begin_navigation_list_blocks(
                "https://learned.test/parked-abort",
                Some("L-parked-abort"),
            );
            let abort_req = PausedRequest::of(
                serde_json::from_value(paused_request_params(
                    "req-parked-abort",
                    "L-parked-abort",
                    "https://learned.test/parked-abort",
                ))
                .expect("valid paused request"),
            );
            let mut abort_held = Held {
                paused: abort_req,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut abort_stage = Stage::Unanswered;
            let ((abort_reply, _), ()) = tokio::join!(
                ctx.act(
                    &mut abort_held,
                    &route_id,
                    &mut abort_stage,
                    Answer::Abort(AbortReason::Aborted),
                ),
                ack_command(&mut played, "Fetch.failRequest"),
            );
            assert!(abort_reply.is_ok());
            assert_eq!(&*ctx.page_document(), "");

            // 4. Committed + pending: pushState does NOT overwrite pending page_document(),
            //    and cancelling pending restores to the updated pushState URL.
            assert!(
                played
                    .send(&[frame_navigated_event(
                        replay::FRAME,
                        None,
                        "L2",
                        "https://spa.test/v1"
                    )])
                    .await
            );
            wait_page_document(&ctx, "https://spa.test/v1").await;

            ctx.set_page_document("https://other.test/next");
            state.begin_navigation_list_blocks("https://other.test/next", Some("L3"));
            assert!(
                played
                    .send(&[navigated_within_document_event(
                        replay::FRAME,
                        "https://spa.test/v2"
                    )])
                    .await
            );
            for _ in 0..50 {
                if &*crate::interception::lock(&state.document_list_blocks).top_document()
                    == "https://spa.test/v2"
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(
                &*ctx.page_document(),
                "https://other.test/next",
                "pushState during pending nav must not clobber loading_failed's pending URL"
            );
            ctx.cancel_pending_navigation(Some("L3"));
            assert_eq!(
                &*ctx.page_document(),
                "https://spa.test/v2",
                "cancelling pending nav restores the updated pushState URL"
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(played);
        drop(ctx);
        drop(base);
        drop(page_events);
        drop(driver);
        drop(live);
        tokio::join!(engine, connection);
    });
}

/// Regression for #1065 R4 B1 + B3 + S1 + S5: full `dispatch` replay of
/// `Page.frameAttached(parentFrameId)`, `Page.frameDetached(remove|swap)`,
/// `Page.frameDetached(main_frame)` (never retires `main_frame`), and
/// `Network.requestWillBeSent(type="Document")` for a late retired-parent child
/// (must NOT register without `Page.frameAttached`).
#[test]
fn dispatch_frame_lifecycle_guards_main_frame_retires_late_children_and_ignores_request_sent() {
    use goodfetch_clean_up_rules::list::List;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-frame-life".to_owned()));
        let page_events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);
        let events = cdp.paused_events(true);

        let base = page_context(&live, &driver, &page_events, cell.subscribe(), None);
        let state = lists_on_page_state(&base, &page_events);
        let ctx = Arc::new(PageContext::new(
            driver.clone(),
            Sender::Page(cell.subscribe()),
            Arc::clone(&state),
            Answers::default(),
            base.policy.clone(),
            base.blocking.clone(),
            Refusals::default(),
            base.run.clone(),
        ));
        base.clear_on_close();
        live.run.identity.spawn(Arc::clone(&ctx).dispatch(events));

        let run_case = async {
            // 1. Commit D1 with `sub-d1`, then commit D2 so `sub-d1` enters `departing_frames`.
            assert!(
                played
                    .send(&[
                        frame_navigated_event(
                            replay::FRAME,
                            None,
                            "L1",
                            "https://clean-up.test/d1"
                        ),
                        json!({
                            "method": "Page.frameAttached",
                            "sessionId": replay::SESSION,
                            "params": {
                                "frameId": "sub-d1",
                                "parentFrameId": replay::FRAME
                            }
                        }),
                        frame_navigated_event(
                            replay::FRAME,
                            None,
                            "L2",
                            "https://clean-up.test/d2"
                        ),
                    ])
                    .await
            );
            wait_page_document(&ctx, "https://clean-up.test/d2").await;

            // 2. S5: Page.frameDetached on main_frame (swap + remove) must NEVER retire main_frame.
            //    Attach `sub-live` + `sub-swap`, swap `sub-swap` out and back, churn 65 transient
            //    iframes, replay late child of `sub-d1` (B3), and replay RequestWillBeSent(Document)
            //    for an unattached `sub-race` (S1).
            let mut batch = vec![
                json!({
                    "method": "Page.frameDetached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": replay::FRAME, "reason": "swap" }
                }),
                json!({
                    "method": "Page.frameDetached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": replay::FRAME, "reason": "remove" }
                }),
                json!({
                    "method": "Page.frameAttached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": "sub-live", "parentFrameId": replay::FRAME }
                }),
                json!({
                    "method": "Page.frameAttached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": "sub-swap", "parentFrameId": replay::FRAME }
                }),
                json!({
                    "method": "Page.frameDetached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": "sub-swap", "reason": "swap" }
                }),
                frame_navigated_event(
                    "sub-swap",
                    Some(replay::FRAME),
                    "L-swap-back",
                    "https://clean-up.test/swapped-back",
                ),
            ];
            for idx in 0..65_u32 {
                let tmp = format!("tmp-{idx}");
                batch.push(json!({
                    "method": "Page.frameAttached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": tmp, "parentFrameId": replay::FRAME }
                }));
                batch.push(json!({
                    "method": "Page.frameDetached",
                    "sessionId": replay::SESSION,
                    "params": { "frameId": tmp, "reason": "remove" }
                }));
            }
            // B3: late child of retired `sub-d1`.
            batch.push(json!({
                "method": "Page.frameAttached",
                "sessionId": replay::SESSION,
                "params": { "frameId": "sub-late-child", "parentFrameId": "sub-d1" }
            }));
            // S1: Network.requestWillBeSent(Document) for `sub-race` without FrameAttached.
            batch.push(json!({
                "method": "Network.requestWillBeSent",
                "sessionId": replay::SESSION,
                "params": {
                    "requestId": "req-sub-race",
                    "loaderId": "L-sub-race",
                    "documentURL": "https://clean-up.test/d1",
                    "request": {
                        "url": "https://clean-up.test/d1",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "High",
                        "referrerPolicy": "strict-origin-when-cross-origin"
                    },
                    "timestamp": 1.0,
                    "wallTime": 1.0,
                    "initiator": { "type": "other" },
                    "type": "Document",
                    "frameId": "sub-race"
                }
            }));
            // Sentinel pushState to synchronize dispatch completion of the entire batch.
            batch.push(navigated_within_document_event(
                replay::FRAME,
                "https://clean-up.test/d2#synced",
            ));
            assert!(played.send(&batch).await);
            wait_page_document(&ctx, "https://clean-up.test/d2#synced").await;

            // S5 + B1: `sub-live` and swapped-back `sub-swap` confirm even with D1's departing Referer.
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/live.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    frame_id: Some("sub-live"),
                    referer: Some("https://clean-up.test/d1"),
                    is_main_frame: false,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/swapped-back.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    frame_id: Some("sub-swap"),
                    referer: Some("https://clean-up.test/d1"),
                    is_main_frame: false,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );
            // B3: `sub-late-child` (attached to retired `sub-d1`) is rejected.
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/late-child.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    frame_id: Some("sub-late-child"),
                    referer: Some("https://clean-up.test/d1"),
                    is_main_frame: false,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );
            // S1: `sub-race` was NOT registered by RequestWillBeSent(Document), so departing Referer rejects it.
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/sub-race.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    frame_id: Some("sub-race"),
                    referer: Some("https://clean-up.test/d1"),
                    is_main_frame: false,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );
            // S2: `sub-d1` was NOT evicted by 65 transient removals.
            state.blocked_by_lists_with_origin(
                "https://clean-up.test/js/sub-d1.js",
                List::Trackers,
                &crate::interception::ListBlockOrigin {
                    frame_id: Some("sub-d1"),
                    is_main_frame: false,
                    ..crate::interception::ListBlockOrigin::default()
                },
            );

            let blocks = state.document_list_blocks(None);
            let urls: Vec<&str> = blocks.iter().map(|b| &*b.url).collect();
            assert_eq!(
                urls,
                vec![
                    "https://clean-up.test/js/live.js",
                    "https://clean-up.test/js/swapped-back.js",
                ]
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(played);
        drop(ctx);
        drop(base);
        drop(page_events);
        drop(driver);
        drop(live);
        tokio::join!(engine, connection);
    });
}

/// Regression for #1065 R4 S10:
/// - failed `Fetch.fulfillRequest` on `Reading::Stop` and `fulfill_stand_in`
///   cancels the pending navigation and restores `page_document()` to D1;
/// - `fetch_from_recording` + `send_on_fetched(Taken::Body)` tracks pending
///   navigation + `page_document()` on 200 and restores D1 when fulfillment fails.
#[test]
fn failed_fulfill_on_reading_stop_and_stand_in_and_recording_taken_body_cancel_cleanly() {
    use goodfetch_clean_up_rules::list::List;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_cache::ResponseSource;
    use goodfetch_engine::response_recording::Replayed;

    use crate::cdp::Fulfill;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start_with_settings(&env, Map::new()).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = watch::Sender::new(PageId("page-s10".to_owned()));
        let events = crate::page_events::tests::started(cell.subscribe(), &driver, &live);
        let cdp = CdpPage::of(&driver);

        let replayed = Arc::new(Replayed::empty(Masks::new()).with_saved_document(
            &url::Url::parse("https://site.test/recorded-doc").unwrap(),
            200,
            vec![("content-type".to_owned(), "text/html".to_owned())],
            Bytes::from_static(b"<html><body>Recorded</body></html>"),
        ));
        let caching = Caching::of(
            ResponseSource::default().recording(replayed),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        );
        let ctx = page_context(&live, &driver, &events, cell.subscribe(), caching);

        let run_case = async {
            // Establish committed D1.
            ctx.set_page_document("https://clean-up.test/d1");
            ctx.state
                .commit_document_list_blocks("L1", "https://clean-up.test/d1");

            // 1. Failed fulfill on Reading::Stop cancels pending and restores D1.
            ctx.set_page_document("https://other.test/stop");
            ctx.state
                .begin_navigation_list_blocks("https://other.test/stop", Some("L-stop"));
            let stop_reader = Reader::new(ScriptedReader {
                after_body: Reading::Stop,
            });
            let stop_paused = send_paused(
                &cdp,
                &mut played,
                paused_response_params(
                    "f-stop",
                    "L-stop",
                    replay::FRAME,
                    "https://other.test/stop",
                    200,
                    &[("Content-Type", "application/octet-stream")],
                ),
            )
            .await;
            tokio::join!(
                ctx.read_document(&stop_reader, &stop_paused, 200, false, None, None),
                async {
                    let read = played.command().await;
                    assert_eq!(read["method"], "Fetch.getResponseBody");
                    assert!(
                        played
                            .send(&[answer(
                                &read,
                                json!({ "body": BASE64.encode(b"ok"), "base64Encoded": true })
                            )])
                            .await
                    );
                    let fulfill = played.command().await;
                    assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                    assert!(
                        played
                            .send(&[cdp_error(&fulfill, "Invalid InterceptionId")])
                            .await
                    );
                }
            );
            assert_eq!(&*ctx.page_document(), "https://clean-up.test/d1");
            assert_eq!(
                ctx.state
                    .cancel_pending_navigation_list_blocks(Some("L-stop")),
                super::CancelOutcome::NotMatched
            );

            // 2. Failed fulfill_stand_in on a main-frame navigation cancels pending and restores D1.
            ctx.set_page_document("https://other.test/stand-in");
            ctx.state
                .begin_navigation_list_blocks("https://other.test/stand-in", Some("L-standin"));
            let standin_paused = send_paused(
                &cdp,
                &mut played,
                paused_request_params("f-standin", "L-standin", "https://other.test/stand-in"),
            )
            .await;
            let standin_held = Held {
                paused: standin_paused,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let stand_in = Fulfill {
                id: standin_held.paused.id().clone(),
                status: 200,
                headers: Vec::new(),
                body: String::new(),
            };
            tokio::join!(
                ctx.fulfill_stand_in(&standin_held, stand_in, List::Trackers),
                async {
                    let fulfill = played.command().await;
                    assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                    assert!(
                        played
                            .send(&[cdp_error(&fulfill, "Invalid InterceptionId")])
                            .await
                    );
                }
            );
            assert_eq!(&*ctx.page_document(), "https://clean-up.test/d1");
            assert_eq!(
                ctx.state
                    .cancel_pending_navigation_list_blocks(Some("L-standin")),
                super::CancelOutcome::NotMatched
            );

            // 3. fetch_from_recording + send_on_fetched(Taken::Body):
            //    (a) on successful fulfill, sets pending + page_document to recorded URL;
            let rec_ok_held = Held {
                paused: send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params("f-rec-ok", "L-rec-ok", "https://site.test/recorded-doc"),
                )
                .await,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut stage_ok = Stage::Unanswered;
            let (reply_ok, routed_ok) = ctx.fetch_from_recording(&rec_ok_held, &mut stage_ok).await;
            assert!(reply_ok.is_ok());
            assert!(routed_ok.is_none());
            let Stage::Fetched { taken, .. } = &stage_ok else {
                panic!("expected Stage::Fetched from fetch_from_recording");
            };
            tokio::join!(
                ctx.send_on_fetched(&rec_ok_held, taken, None),
                ack_command(&mut played, "Fetch.fulfillRequest"),
            );
            assert_eq!(&*ctx.page_document(), "https://site.test/recorded-doc");
            assert_eq!(
                ctx.state
                    .cancel_pending_navigation_list_blocks(Some("L-rec-ok")),
                super::CancelOutcome::Cancelled {
                    restored_url: Arc::from("https://clean-up.test/d1"),
                }
            );
            ctx.set_page_document("https://clean-up.test/d1");

            //    (b) on failed fulfill, cancels pending and restores page_document to D1.
            let rec_fail_held = Held {
                paused: send_paused(
                    &cdp,
                    &mut played,
                    paused_request_params(
                        "f-rec-fail",
                        "L-rec-fail",
                        "https://site.test/recorded-doc",
                    ),
                )
                .await,
                overrides: Overrides::default(),
                navigation: true,
                own_fetch: false,
                no_cache_store: false,
            };
            let mut stage_fail = Stage::Unanswered;
            let (reply_fail, _) = ctx
                .fetch_from_recording(&rec_fail_held, &mut stage_fail)
                .await;
            assert!(reply_fail.is_ok());
            let Stage::Fetched { taken, .. } = &stage_fail else {
                panic!("expected Stage::Fetched from fetch_from_recording");
            };
            tokio::join!(ctx.send_on_fetched(&rec_fail_held, taken, None), async {
                let fulfill = played.command().await;
                assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
                assert!(
                    played
                        .send(&[cdp_error(&fulfill, "Invalid InterceptionId")])
                        .await
                );
            });
            assert_eq!(&*ctx.page_document(), "https://clean-up.test/d1");
            assert_eq!(
                ctx.state
                    .cancel_pending_navigation_list_blocks(Some("L-rec-fail")),
                super::CancelOutcome::NotMatched
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(played);
        drop(ctx);
        drop(events);
        drop(driver);
        drop(live);
        tokio::join!(engine, connection);
    });
}

/// Regression for #1065 R5 B1 (+ B2 `PageState::has_document_list_blocks` check):
/// failing `Fetch.continueResponse` (`Invalid InterceptionId`) on a 200 OK
/// main-frame navigation across `stored_or_sent_on` (both direct send-on and
/// `StoreOutcome::ReadBody`), `apply_reading(Reading::AsItCame)`, and
/// `send_on_fetched(Taken::Nothing)` cancels the pending navigation and restores
/// `page_document()` and `top_document()` on `FreshInitial` and
/// `ParkedAfterReset`, while a failing `continueResponse` on a subframe leaves
/// the pending main-frame navigation intact.
#[test]
fn failed_continue_response_cancels_pending_navigation_and_restores_document_state() {
    use goodfetch_clean_up_rules::list::List;

    let mut settings = Map::new();
    settings.insert("cache".to_owned(), json!({ "mode": "revalidate" }));

    with_harness(settings, false, true, |mut h| async move {
        async fn fail_continue_response(played: &mut Played) {
            let mut cmd = played.command().await;
            if cmd["method"] == "Fetch.getResponseBody" {
                assert!(
                    played
                        .send(&[answer(
                            &cmd,
                            json!({ "body": BASE64.encode(b"<html>ok</html>"), "base64Encoded": true })
                        )])
                        .await
                );
                cmd = played.command().await;
            }
            assert_eq!(cmd["method"], "Fetch.continueResponse");
            assert!(
                played
                    .send(&[cdp_error(&cmd, "Invalid InterceptionId")])
                    .await
            );
        }

        let top_doc = |ctx: &PageContext| lock(&ctx.state.document_list_blocks).top_document();

        // 1. FreshInitial + stored_or_sent_on (no storing): failed continueResponse
        //    restores both page_document() and top_document() to "".
        let fresh_url = "https://learned.test/fresh-200";
        h.context.set_page_document(fresh_url);
        h.context
            .state
            .begin_navigation_list_blocks(fresh_url, Some("L-fresh"));
        let fresh_paused = h
            .paused("f-fresh", "L-fresh", replay::FRAME, fresh_url, 200, &[])
            .await;
        tokio::join!(
            h.context.stored_or_sent_on(&fresh_paused, None, None),
            fail_continue_response(&mut h.played),
        );
        assert_eq!(&*h.context.page_document(), "");
        assert_eq!(&*top_doc(&h.context), "");
        assert_eq!(
            h.context
                .state
                .cancel_pending_navigation_list_blocks(Some("L-fresh")),
            super::CancelOutcome::NotMatched
        );

        // Transition to ParkedAfterReset (commit D1, then reset + bump generation).
        h.context.set_page_document("https://clean-up.test/d1");
        h.context
            .state
            .commit_document_list_blocks("L1", "https://clean-up.test/d1");
        h.context.state.reset_document_list_blocks();
        h.context
            .state
            .reset_generation
            .fetch_add(1, crate::sync::Ordering::AcqRel);
        assert_eq!(&*h.context.page_document(), "");

        // 2. ParkedAfterReset + stored_or_sent_on (StoreOutcome::ReadBody) with a
        //    buffered unconfirmed block: failed continueResponse restores "" and
        //    clears `has_document_list_blocks` to false (B1 + B2).
        let store_url = "https://learned.test/parked-store";
        h.context.set_page_document(store_url);
        h.context
            .state
            .begin_navigation_list_blocks(store_url, Some("L-store"));
        h.context.state.blocked_by_lists_with_origin(
            "https://learned.test/js/ambig.js",
            List::Trackers,
            &crate::interception::ListBlockOrigin {
                network_id: Some("net-ambig-parked"),
                is_main_frame: true,
                ..crate::interception::ListBlockOrigin::default()
            },
        );
        assert!(
            h.context
                .state
                .has_document_list_blocks
                .load(crate::sync::Ordering::Acquire)
        );
        let store_paused = h
            .paused(
                "f-store",
                "L-store",
                replay::FRAME,
                store_url,
                200,
                &[
                    ("Content-Type", "text/html"),
                    ("Cache-Control", "max-age=60"),
                ],
            )
            .await;
        let storing = Storing {
            network_id: store_paused.network_id().cloned(),
            request: goodfetch_engine::response_cache::CacheRequest::new(
                "GET",
                &url::Url::parse(store_url).expect("valid url"),
                &[],
                Bytes::new(),
            ),
            kept_out: None,
            stale: None,
            navigation: true,
            scope: EntryScope::default(),
            no_cache_store: false,
        };
        tokio::join!(
            h.context.stored_or_sent_on(
                &store_paused,
                Some(storing),
                Some(super::ReadBody::Whole(Bytes::from_static(
                    b"<html>ok</html>"
                ))),
            ),
            fail_continue_response(&mut h.played),
        );
        assert_eq!(&*h.context.page_document(), "");
        assert_eq!(&*top_doc(&h.context), "");
        assert!(
            !h.context
                .state
                .has_document_list_blocks
                .load(crate::sync::Ordering::Acquire),
            "cancelling pending nav on ParkedAfterReset must clear has_document_list_blocks"
        );

        // 3. ParkedAfterReset + apply_reading(Reading::AsItCame): failed continueResponse
        //    restores both page_document() and top_document() to "".
        let reader_url = "https://learned.test/parked-reader";
        h.context.set_page_document(reader_url);
        h.context
            .state
            .begin_navigation_list_blocks(reader_url, Some("L-reader"));
        let reader = Reader::new(ScriptedReader {
            after_body: Reading::AsItCame,
        });
        let reader_paused = h
            .paused(
                "f-reader",
                "L-reader",
                replay::FRAME,
                reader_url,
                200,
                &[("Content-Type", "text/html")],
            )
            .await;
        tokio::join!(
            h.context
                .read_document(&reader, &reader_paused, 200, false, None, None),
            fail_continue_response(&mut h.played),
        );
        assert_eq!(&*h.context.page_document(), "");
        assert_eq!(&*top_doc(&h.context), "");

        // 4. ParkedAfterReset + send_on_fetched(Taken::Nothing(None)): failed continueResponse
        //    restores both page_document() and top_document() to "".
        let fetched_url = "https://learned.test/parked-fetched";
        h.context.set_page_document(fetched_url);
        h.context
            .state
            .begin_navigation_list_blocks(fetched_url, Some("L-fetched"));
        let fetched_paused = h
            .paused(
                "f-fetched",
                "L-fetched",
                replay::FRAME,
                fetched_url,
                200,
                &[],
            )
            .await;
        let fetched_held = Held {
            paused: fetched_paused,
            overrides: Overrides::default(),
            navigation: true,
            own_fetch: false,
            no_cache_store: false,
        };
        tokio::join!(
            h.context
                .send_on_fetched(&fetched_held, &Taken::Nothing(None), None),
            fail_continue_response(&mut h.played),
        );
        assert_eq!(&*h.context.page_document(), "");
        assert_eq!(&*top_doc(&h.context), "");

        // 5. Non-main-frame (subframe) failing continueResponse must NOT cancel an
        //    active pending main-frame navigation.
        let main_pending_url = "https://site.test/main-pending";
        h.context.set_page_document(main_pending_url);
        h.context
            .state
            .begin_navigation_list_blocks(main_pending_url, Some("L-main-live"));
        let sub_paused = h
            .paused(
                "f-sub",
                "L-main-live",
                "sub-frame-1",
                "https://site.test/sub",
                200,
                &[],
            )
            .await;
        tokio::join!(
            h.context.stored_or_sent_on(&sub_paused, None, None),
            fail_continue_response(&mut h.played),
        );
        assert_eq!(&*h.context.page_document(), main_pending_url);
        assert_eq!(&*top_doc(&h.context), main_pending_url);

        (h, ())
    });
}

/// Synchronous `dispatch_paused` admission for Wall refetch (I1 S1/S3/S4/S5):
/// - pre-clear `SuppressingReloads` suppresses main-frame reloads inline
///   (zero `C5.spawns`, skipping armed routes);
/// - `begin_refetching()` admits only the first non-redirect request and its
///   3xx redirect chain (matching `network_id` or `last_paused_id`), while
///   suppressing stray pre-refetch redirects, 2nd non-redirect navigations
///   (`location.reload`, `<meta refresh>`, `Refresh:`, `form.submit`), and
///   unrelated redirects inline with zero `C5.spawns`;
/// - child frames and subresources are never suppressed;
/// - `Restoring` fulfills the first-served URL locally and suppresses any
///   mismatched URL inline (ADR 0052; #1071).
#[test]
fn wall_refetch_dispatch_paused_admits_single_request_and_redirect_chain_and_suppresses_reloads_inline()
 {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::route::UrlMatcher;

    use super::Answering;
    use crate::interception::{Interception, PageInterception, Scope};

    with_harness(Map::new(), false, false, |mut h| async move {
        let page_id = PageId("page-wall-refetch-dispatch".to_owned());
        let cell = watch::Sender::new(page_id);
        let session = crate::interception::tests::session_side();
        let page_interception =
            PageInterception::joined(&cell.subscribe(), &session.pending, &h.context.state);
        // Arm a catch-all route so `request_waits` would return `true` (spawning
        // a task) if `dispatch_paused` did not short-circuit Wall refetch actions.
        let _route = Interception::arm(
            Scope::Page(&page_interception),
            &UrlMatcher::Glob {
                pattern: "**/*".to_owned(),
            },
            &h.live.client,
            &RequestId::Number(99),
        )
        .expect("route arms");

        let ctx = Arc::new(h.context);
        let mut answering = Answering::new(h.live.run.identity.clone());
        let spawns = || {
            h.live
                .run
                .identity
                .metrics()
                .counted_work()
                .read(Row::InterceptedSpawns)
        };

        let guard = page_interception.wall_refetch("news.test");

        // 1. S1: Before `begin_refetching()`, pre-clear timers are suppressed inline.
        let pre_clear = send_paused(
            &h.cdp,
            &mut h.played,
            paused_request_params("r-pre", "net-pre", "https://news.test/article"),
        )
        .await;
        ctx.dispatch_paused(pre_clear, &mut answering);
        assert!(
            !answering.is_empty(),
            "suppressed pre-clear request must run inline on answering (waits = false)"
        );
        let ((), ()) = tokio::join!(
            answering.drain(),
            expect_fail_request(&mut h.played, "Aborted")
        );
        assert_eq!(spawns(), 0, "pre-clear suppression must spawn zero tasks");

        // 2. Open single refetch slot (`Refetching { admitted: None }`).
        guard.begin_refetching();

        // Stray pre-refetch redirect before initial request is admitted -> suppressed inline.
        let stray_pre_redir = send_paused(
            &h.cdp,
            &mut h.played,
            json!({
                "requestId": "r-stray-pre",
                "networkId": "net-old",
                "redirectedRequestId": "r-old-0",
                "frameId": replay::FRAME,
                "resourceType": "Document",
                "request": {
                    "url": "https://news.test/old-redirect",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
            }),
        )
        .await;
        ctx.dispatch_paused(stray_pre_redir, &mut answering);
        let ((), ()) = tokio::join!(
            answering.drain(),
            expect_fail_request(&mut h.played, "Aborted")
        );
        assert_eq!(
            spawns(),
            0,
            "stray pre-refetch redirect must spawn zero tasks"
        );

        // 3. First non-redirect main-frame request is ADMITTED (`wall_refetch_action == None`).
        let first = send_paused(
            &h.cdp,
            &mut h.played,
            paused_request_params("r-1", "net-1", "https://news.test/article"),
        )
        .await;
        assert!(
            ctx.state.wall_refetch_action(&first).is_none(),
            "first non-redirect refetch request must be admitted"
        );

        // 4. 3xx redirect hop 1 matching `network_id` & `last_paused_id` is ADMITTED.
        let hop1 = send_paused(
            &h.cdp,
            &mut h.played,
            json!({
                "requestId": "r-2",
                "networkId": "net-1",
                "redirectedRequestId": "r-1",
                "frameId": replay::FRAME,
                "resourceType": "Document",
                "request": {
                    "url": "https://edge.news.test/step1",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
            }),
        )
        .await;
        assert!(
            ctx.state.wall_refetch_action(&hop1).is_none(),
            "3xx redirect hop matching network_id / last_paused_id must be admitted"
        );

        // 5. 3xx redirect hop 2 matching updated `last_paused_id` (even without `networkId`) is ADMITTED.
        let hop2 = send_paused(
            &h.cdp,
            &mut h.played,
            json!({
                "requestId": "r-3",
                "redirectedRequestId": "r-2",
                "frameId": replay::FRAME,
                "resourceType": "Document",
                "request": {
                    "url": "https://edge.news.test/final",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
            }),
        )
        .await;
        assert!(
            ctx.state.wall_refetch_action(&hop2).is_none(),
            "chained 3xx redirect hop matching updated last_paused_id must be admitted"
        );

        // 6. 2nd non-redirect main-frame request (location.reload / meta-refresh / Refresh: / form.submit POST)
        //    is SUPPRESSED inline with zero `C5.spawns`.
        for (req_id, net_id, method, url) in [
            ("r-reload", "net-2", "GET", "https://news.test/article"),
            ("r-meta", "net-3", "GET", "https://news.test/refresh"),
            ("r-form", "net-4", "POST", "https://news.test/submit"),
        ] {
            let extra = send_paused(
                &h.cdp,
                &mut h.played,
                json!({
                    "requestId": req_id,
                    "networkId": net_id,
                    "frameId": replay::FRAME,
                    "resourceType": "Document",
                    "request": {
                        "url": url,
                        "method": method,
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                }),
            )
            .await;
            ctx.dispatch_paused(extra, &mut answering);
            let ((), ()) = tokio::join!(
                answering.drain(),
                expect_fail_request(&mut h.played, "Aborted")
            );
        }
        assert_eq!(
            spawns(),
            0,
            "suppressed 2nd navigations must spawn zero tasks"
        );

        // Unrelated redirect from another network_id + redirectedRequestId is SUPPRESSED inline.
        let stray_redir = send_paused(
            &h.cdp,
            &mut h.played,
            json!({
                "requestId": "r-stray-2",
                "networkId": "net-unrelated",
                "redirectedRequestId": "r-unrelated",
                "frameId": replay::FRAME,
                "resourceType": "Document",
                "request": {
                    "url": "https://news.test/stray",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
            }),
        )
        .await;
        ctx.dispatch_paused(stray_redir, &mut answering);
        let ((), ()) = tokio::join!(
            answering.drain(),
            expect_fail_request(&mut h.played, "Aborted")
        );
        assert_eq!(spawns(), 0);

        // 7. Subresources and child frames have `main_document == false` and are never suppressed.
        let child_doc = send_paused(
            &h.cdp,
            &mut h.played,
            json!({
                "requestId": "r-child",
                "networkId": "net-child",
                "frameId": "child-frame-1",
                "resourceType": "Document",
                "request": {
                    "url": "https://cmp.test/frame",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "High",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
            }),
        )
        .await;
        assert!(!ctx.main_document(&child_doc));
        let subresource = send_paused(
            &h.cdp,
            &mut h.played,
            paused_subresource_params("r-sub", "net-sub", "https://news.test/app.js", "Script"),
        )
        .await;
        assert!(!ctx.main_document(&subresource));

        // 8. `Restoring` fulfills matching first-served URL locally and suppresses mismatched URLs inline.
        assert!(guard.begin_restore(
            "https://news.test/article",
            200,
            "text/html; charset=utf-8".to_owned(),
            b"<html><title>Short paywall</title></html>",
        ));
        let mismatch = send_paused(
            &h.cdp,
            &mut h.played,
            paused_request_params("r-mismatch", "net-mismatch", "https://news.test/challenged"),
        )
        .await;
        ctx.dispatch_paused(mismatch, &mut answering);
        let ((), ()) = tokio::join!(
            answering.drain(),
            expect_fail_request(&mut h.played, "Aborted")
        );

        let restore_req = send_paused(
            &h.cdp,
            &mut h.played,
            paused_request_params("r-rest", "net-rest", "https://news.test/article"),
        )
        .await;
        ctx.dispatch_paused(restore_req, &mut answering);
        let ((), ()) = tokio::join!(answering.drain(), async {
            let fulfill = h.played.command().await;
            assert_eq!(fulfill["method"], "Fetch.fulfillRequest");
            assert_eq!(fulfill["params"]["responseCode"], json!(200));
            assert!(h.played.send(&[answer(&fulfill, json!({}))]).await);
        });
        assert_eq!(
            spawns(),
            0,
            "restore fulfill and mismatch suppress must spawn zero tasks"
        );

        drop(guard);
        let after = send_paused(
            &h.cdp,
            &mut h.played,
            paused_request_params("r-after", "net-after", "https://news.test/article"),
        )
        .await;
        assert!(ctx.state.wall_refetch_action(&after).is_none());

        h.context = Arc::try_unwrap(ctx).ok().expect("only test holds ctx");
        (h, ())
    });
}

/// `PageContext::scheduled` must not leave `egress_refused` in
/// `PageState.failure` while `wall_refetch` is in `SuppressingReloads` or
/// `Restoring`, and must resume leaving `egress_refused` once the guard drops
/// (ADR 0052; #1071).
#[test]
fn wall_refetch_scheduled_disallowed_scheme_ignored_while_suppressing_or_restoring() {
    use crate::interception::PageInterception;

    with_harness(Map::new(), false, false, |h| async move {
        let page_id = PageId("page-wall-refetch-scheduled".to_owned());
        let cell = watch::Sender::new(page_id);
        let session = crate::interception::tests::session_side();
        let page_interception =
            PageInterception::joined(&cell.subscribe(), &session.pending, &h.context.state);

        // Starts in `SuppressingReloads`: scheduled `data:` navigation must be ignored.
        let guard = page_interception.wall_refetch("news.test");
        h.context
            .scheduled(replay::FRAME, "data:text/html,<h1>x</h1>");
        assert!(
            page_interception.take_failure().is_none(),
            "scheduled disallowed scheme must be ignored during SuppressingReloads"
        );

        // During `Restoring`: scheduled `data:` navigation must be ignored.
        assert!(guard.begin_restore(
            "https://news.test/article",
            200,
            "text/html".to_owned(),
            b"<html>Short paywall</html>",
        ));
        h.context
            .scheduled(replay::FRAME, "data:text/html,<h1>y</h1>");
        assert!(
            page_interception.take_failure().is_none(),
            "scheduled disallowed scheme must be ignored during Restoring"
        );

        // During `Refetching`: scheduled `data:` leaves `egress_refused` (so a
        // non-refused refetch never silently drops a violation), and
        // `clear_refetch_failure()` clears it cleanly on refusal teardown.
        guard.begin_refetching();
        h.context
            .scheduled(replay::FRAME, "data:text/html,<h1>z</h1>");
        guard.clear_refetch_failure();
        assert!(
            page_interception.take_failure().is_none(),
            "clear_refetch_failure must clear egress_refused accrued during Refetching"
        );

        // Once the guard drops, scheduled disallowed schemes leave `egress_refused` again.
        drop(guard);
        h.context
            .scheduled(replay::FRAME, "data:text/html,<h1>after</h1>");
        let after = page_interception
            .take_failure()
            .expect("scheduled disallowed scheme must leave egress_refused after guard drops");
        assert_eq!(after.code(), "egress_refused");

        (h, ())
    });
}

/// During `Refetching`, `stage_read_paused_with_headers` retains the decoded
/// main-frame response body on `WallRefetchGuard` across `suppress_reloads()`
/// (including `#hop` request IDs) and drops it on `begin_restore()` so S6/S7
/// classification never loses the body to `about:blank`/`blob:`/`data:`
/// eviction (ADR 0052; #1071).
#[test]
fn wall_refetch_retains_fetch_staged_body_across_suppress_reloads_and_releases_on_restore() {
    use crate::interception::PageInterception;

    with_harness(Map::new(), false, false, |mut h| async move {
        let page_id = PageId("page-wall-refetch-body".to_owned());
        let cell = watch::Sender::new(page_id);
        let session = crate::interception::tests::session_side();
        let page_interception =
            PageInterception::joined(&cell.subscribe(), &session.pending, &h.context.state);

        let guard = page_interception.wall_refetch("anubis.test");
        guard.begin_refetching();

        let paused = h
            .paused(
                "fetch-refetch-1",
                "net-refetch-1",
                replay::FRAME,
                "https://anubis.test/article",
                200,
                &[("Content-Type", "text/html")],
            )
            .await;
        let body_bytes = Bytes::from_static(
            b"<html><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></html>",
        );
        h.context
            .stage_read_paused(&paused, &super::ReadBody::Whole(body_bytes));

        assert!(
            guard
                .response_body_text("net-refetch-1#1")
                .is_some_and(|text| text.contains("anubis/static/js/main.mjs")),
            "Refetching must retain staged main-frame body keyed by base request_id"
        );
        assert!(guard.response_body_text("other-loader").is_none());

        guard.suppress_reloads();
        assert!(
            guard
                .response_body_text("net-refetch-1")
                .is_some_and(|text| text.contains("anubis/static/js/main.mjs")),
            "suppress_reloads must preserve the staged refetch body for classify_reloaded_block"
        );

        assert!(guard.begin_restore(
            "https://anubis.test/article",
            200,
            "text/html".to_owned(),
            b"<html>Short paywall</html>",
        ));
        assert!(
            guard.response_body_text("net-refetch-1").is_none(),
            "begin_restore must release the staged refetch body"
        );

        (h, ())
    });
}
