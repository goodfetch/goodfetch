//! `discovered_api` replay cursor, waiter, and kept-responses tests.

use std::sync::Arc;
use std::time::Duration;

use crate::sync::{AtomicU64, Ordering};

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_frontier::{DomainKeys, Pace};
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{RemovedFieldsSlot, ServedDocument};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::fetch::KeptResponseUrl;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::events::{BODY_UNAVAILABLE, RESPONSE_BODY};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::waits::PAGE_WAIT_FOR_RESPONSE;
use serde_json::json;
use tokio::sync::Notify;
use url::Url;

use super::fixtures::{AllowHops, AlwaysLiveLease, LiveRun, loopback_browser_run_tier};
use crate::chain::Following;
use crate::content_types::ContentTypes;
use crate::discovered_api::{Call as ApiCall, Plan, infer};
use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
use crate::gate::{FetchAdmission, HandOver, HandOverInputs, ReservedSend, RunHandOver};
use crate::headers::Headers;
use crate::kept_responses::KeptResponsesConfig;
use crate::site_preferences::{RobotsTxtCopies, SitePreferences};
use crate::tiers::{FetchTiers, calls};
use crate::untouched::{UntouchedDemand, UntouchedReaders};

struct WholeBody(Option<Bytes>);

impl Body for WholeBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let chunk = self.0.take();
        Box::pin(async move { Ok(chunk) })
    }
}

fn json_response(body: &str) -> Sent {
    let mut headers = Headers::new();
    headers.push("content-type", "application/json");
    Sent {
        status: 200,
        headers,
        body: Box::new(WholeBody(Some(Bytes::from(body.to_owned())))),
        reused: false,
        decoded: true,
        certificate_exception: None,
        custom_tls: false,
        origin: None,
        forwarded: false,
    }
}

fn build_test_hand_over(
    live: &LiveRun,
    run: &Arc<BrowserRun>,
    http: &crate::tiers::HttpTier,
    resolved: &goodfetch_engine::settings::Resolved,
    kept_config: KeptResponsesConfig,
) -> Arc<HandOver> {
    let of_run = Arc::new(RunHandOver {
        run: Arc::clone(run),
        keys: DomainKeys::of(resolved),
        politeness: None,
        crawl_delays: None,
        domain_delay: Duration::ZERO,
        domain_concurrency: None,
        adaptive_delay: false,
        pace: Pace::of(resolved),
        site_preferences: SitePreferences::of(resolved),
        robots_txt: RobotsTxtCopies::of(&run.identity, &run.own_robots_txt),
        egress: Arc::new(
            goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str])
                .unwrap()
                .with_private_ranges(&["127.0.0.1"])
                .unwrap(),
        ),
        hops: Arc::new(AllowHops),
        addresses: Some(http.address_check()),
        following: Following::of(resolved),
        pending_bytes: crate::PendingBytes::for_run(run.identity.metrics()),
    });
    let attempt_bytes = of_run.pending_bytes.attempt();
    let permit = run
        .governor
        .share()
        .try_admit(WorkKind::Http)
        .expect("test run admits one HTTP permit");
    Arc::new(HandOver::new(HandOverInputs {
        of_run,
        crawl_request: "req-1".to_owned(),
        domain_key: "127.0.0.1".to_owned(),
        second_copies: live.second_copies.clone(),
        lease: Arc::new(AlwaysLiveLease),
        lease_epoch: 1,
        fetch_admission: FetchAdmission::holding(permit),
        reserved_send: ReservedSend::at(None),
        attempt_bytes,
        page_check: None,
        extractor: None,
        encoding: None,
        content_types: ContentTypes::of(&json!(["text/html"])).unwrap(),
        handle_statuses: std::collections::BTreeSet::new(),
        untouched: Arc::new(UntouchedReaders::of(
            UntouchedDemand::default(),
            &CountedWork::default(),
        )),
        kept_config: Some(kept_config),
        warc: None,
        site_files: None,
        conditional_revisit: None,
        label_settings: Values::default(),
    }))
}

fn open_discovered_api_page(
    live: &LiveRun,
    transport: Arc<dyn Transport>,
    plan: Plan,
    kept_config: KeptResponsesConfig,
) -> (FetchTiers, PageId) {
    let run_map = json!({ "site_preferences.respect_robots_txt": false });
    let run_layer = Values::read(
        goodfetch_protocol::settings::SettingsLayer::Run,
        run_map.as_object().unwrap(),
        Product::Foxhound,
    )
    .unwrap();
    let resolved = resolve(
        &Layers {
            run: run_layer,
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let (mut http, _) = loopback_browser_run_tier(&resolved);
    http.with_test_transport(Arc::clone(&transport));
    let run = BrowserRun::of(&live.parts, &live.engine);
    let hand_over = build_test_hand_over(live, &run, &http, &resolved, kept_config);
    let page_id = PageId("document-1".to_owned());
    let feed_url = goodfetch_engine::ParsedUrl::parse("http://127.0.0.1/feed").unwrap();
    let document = Arc::new(ServedDocument {
        run,
        url: feed_url.clone(),
        base_url: feed_url,
        html: bytestring::ByteString::from_static("<html></html>"),
        extractor: None,
        tree: None,
        formats: None,
        removed_fields: Arc::new(RemovedFieldsSlot::default()),
    });
    let tiers = FetchTiers::serving(transport);
    tiers
        .served
        .insert_test_discovered_api_page(&page_id, document, http, hand_over);
    tiers.replay_on(&page_id, plan);
    (tiers, page_id)
}

struct StallFirstTransport {
    first_started: Arc<Notify>,
    release_first: Arc<Notify>,
    page1_requests: AtomicU64,
}

impl Transport for StallFirstTransport {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let url = hop.url.as_str().to_owned();
        Box::pin(async move {
            if url.ends_with("page=1") {
                if self.page1_requests.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.first_started.notify_one();
                    self.release_first.notified().await;
                }
                return Ok(json_response(r#"{"items":["a"]}"#));
            }
            if url.ends_with("page=2") {
                return Ok(json_response(r#"{"items":["b"]}"#));
            }
            Ok(json_response(r#"{"items":[]}"#))
        })
    }
}

/// Dropping `replayed_kept_response` mid-await while `sent` is in flight
/// must not corrupt `Replay` or abandon remaining pages in the series; the
/// next `replayed_kept_responses` retries the in-flight call and completes
/// the whole series.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async cancel-safety regression test"
)]
#[tokio::test]
async fn replayed_kept_response_is_cancel_safe_across_dropped_step() {
    let live = LiveRun::start().await;
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let transport = Arc::new(StallFirstTransport {
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
        page1_requests: AtomicU64::new(0),
    });
    let doc = Url::parse("http://127.0.0.1/feed").unwrap();
    let plan = infer(
        &doc,
        &[
            ApiCall {
                url: Url::parse("http://127.0.0.1/api/items?page=1").unwrap(),
                json: json!({ "items": ["a"] }),
            },
            ApiCall {
                url: Url::parse("http://127.0.0.1/api/items?page=2").unwrap(),
                json: json!({ "items": ["b"] }),
            },
        ],
    )
    .expect("page-number plan");
    let kept_config = KeptResponsesConfig::compile(
        &[KeptResponseUrl::Glob("**/api/items*".to_owned())],
        1024 * 1024,
    )
    .unwrap();
    let (tiers, page_id) = open_discovered_api_page(
        &live,
        Arc::clone(&transport) as Arc<dyn Transport>,
        plan,
        kept_config,
    );

    let pattern_page2 = UrlPattern::glob("**/api/items?page=2").unwrap();
    {
        let mut waited = Box::pin(tiers.replayed_kept_response(&page_id, &pattern_page2));
        tokio::select! {
            _ = &mut waited => panic!("expected first fetch to remain stalled"),
            () = first_started.notified() => {
                // Drop `waited` mid-await while `page=1` is in flight.
            }
        }
    }
    release_first.notify_waiters();

    let listed = tiers
        .replayed_kept_responses(&page_id, None)
        .await
        .expect("cancel-safe replay must retry page=1 and continue to page=2");
    let urls: Vec<&str> = listed.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            "http://127.0.0.1/api/items?page=1",
            "http://127.0.0.1/api/items?page=2",
            "http://127.0.0.1/api/items?page=3",
        ]
    );
    assert_eq!(
        transport.page1_requests.load(Ordering::SeqCst),
        2,
        "the dropped page=1 call must be retried rather than skipped"
    );

    live.finish().await;
}

struct LargeJsonTransport(String);

impl Transport for LargeJsonTransport {
    fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let body = self.0.clone();
        Box::pin(async move { Ok(json_response(&body)) })
    }
}

/// When a `wait_for_response` waiter is armed concurrently with
/// `kept_response` on `discovered_api`, `response.body` must honour
/// `fetch.kept_responses.max_size` (returning `body_unavailable`) rather
/// than serving the uncapped `page.bodies` copy.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async max_size precedence regression test"
)]
#[tokio::test]
async fn replayed_concurrent_wait_for_and_kept_response_enforces_max_size() {
    let live = LiveRun::start().await;
    let payload = r#"{"items":["0123456789abcdef0123456789abcdef0123456789abcdef"]}"#;
    assert!(payload.len() > 16);
    let transport: Arc<dyn Transport> = Arc::new(LargeJsonTransport(payload.to_owned()));
    let doc = Url::parse("http://127.0.0.1/feed").unwrap();
    let plan = infer(
        &doc,
        &[ApiCall {
            url: Url::parse("http://127.0.0.1/api/big").unwrap(),
            json: json!({ "items": ["x"] }),
        }],
    )
    .expect("once plan");
    let kept_config =
        KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/big*".to_owned())], 16)
            .unwrap();
    let (tiers, page_id) = open_discovered_api_page(&live, transport, plan, kept_config);

    // Arm a matching `page.wait_for_response` waiter so `deliver_replayed`
    // stores in both `page.bodies` and `kept` (as `PastMaxSize`).
    let page = tiers.served_page(&page_id).expect("served page open");
    let matcher = UrlMatcher::Glob {
        pattern: "**/api/big*".to_owned(),
    };
    let waiter = calls::replayed::arm(
        &tiers.served,
        &page_id,
        &page,
        (
            PAGE_WAIT_FOR_RESPONSE.name,
            calls::replayed::WaitKind::Exchange,
        ),
        (Some(&matcher), Some(Some(5_000))),
    );
    drop(page);

    let pattern = UrlPattern::glob("**/api/big*").unwrap();
    let response = tiers
        .replayed_kept_response(&page_id, &pattern)
        .await
        .expect("kept_response receives the response");
    let _exchange = waiter.await.expect("waiter answered concurrently");

    let page = tiers.served_page(&page_id).expect("served page open");
    let body_err = calls::body(
        &tiers.served,
        &page_id,
        page,
        RESPONSE_BODY.name,
        &response.request_id,
    )
    .await
    .expect_err("response.body must enforce fetch.kept_responses.max_size");
    assert_eq!(body_err.code(), BODY_UNAVAILABLE.name);
    assert!(
        body_err
            .to_string()
            .contains("fetch.kept_responses.max_size"),
        "error should name fetch.kept_responses.max_size: {body_err}"
    );

    live.finish().await;
}

struct ShiftJisJsonTransport;

impl Transport for ShiftJisJsonTransport {
    fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let mut headers = Headers::new();
            headers.push("content-type", "application/json; charset=sjis");
            Ok(Sent {
                status: 200,
                headers,
                body: Box::new(WholeBody(Some(Bytes::from_static(br#"{"items":["x"]}"#)))),
                reused: false,
                decoded: true,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }
}

/// `discovered_api` replayed responses (`deliver_replayed`) preserve their
/// `Content-Type` header for `BodyHandle.encoding` resolution (ADR 0119).
/// Covers: `story:11-85`
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async discovered_api replay encoding test"
)]
#[tokio::test]
async fn replayed_body_handle_resolves_content_type_charset() {
    let live = LiveRun::start().await;
    let transport: Arc<dyn Transport> = Arc::new(ShiftJisJsonTransport);
    let doc = Url::parse("http://127.0.0.1/feed").unwrap();
    let plan = infer(
        &doc,
        &[ApiCall {
            url: Url::parse("http://127.0.0.1/api/sjis").unwrap(),
            json: json!({ "items": ["x"] }),
        }],
    )
    .expect("once plan");
    let kept_config =
        KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/sjis*".to_owned())], 1024)
            .unwrap();
    let (tiers, page_id) = open_discovered_api_page(&live, transport, plan, kept_config);

    let pattern = UrlPattern::glob("**/api/sjis*").unwrap();
    let response = tiers
        .replayed_kept_response(&page_id, &pattern)
        .await
        .expect("replayed response arrives");
    let page = tiers.served_page(&page_id).expect("served page open");
    let raw_handle = calls::body(
        &tiers.served,
        &page_id,
        page,
        RESPONSE_BODY.name,
        &response.request_id,
    )
    .await
    .expect("replayed response.body succeeds");
    let handle: goodfetch_protocol::page::BodyHandle =
        serde_json::from_str(raw_handle.get()).expect("BodyHandle JSON");
    assert_eq!(handle.encoding, "Shift_JIS");

    live.finish().await;
}
