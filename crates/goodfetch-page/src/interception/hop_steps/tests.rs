//! Unit tests for shared Interception Steps 5–7 (`interception::hop_steps`,
//! spec #5114, ticket #5140).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_cdp::generated::{fetch, network};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::politeness::{
    PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness, SharedPolitenessParts,
};
use goodfetch_engine::response_cache::{
    CacheRequest, Caching, Capture, Capturing, NotRecorded, ResponseHead, ResponseSource, Served,
    Source,
};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::secrets::{Carried, Keychain, Secrets};
use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CALL_CANCELLED, CancelledBy, ClosedValue};
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::page::request::{PageRequestParams, SecretHeader};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{RESPONSE_NOT_RECORDED, RUN_STATE_UNAVAILABLE, RunId};
use goodfetch_protocol::secrets::{
    SECRET_DOMAIN_NOT_ALLOWED, SECRET_INPUT_REFUSED, SECRET_UNAVAILABLE,
};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::{TestEnv, runtime};
use serde_json::{Map, Value, json};

use super::{
    HopAdmissionError, HopSecretFillError, HopSecrets, RecordingLookup,
    admit_and_fill_admitted_hop_secrets, admit_hop_secrets, admit_live_hop,
    admit_replay_redirect_secrets, capture_outgoing_request, capture_sent_at,
    classify_recording_source, fill_admitted_hop_secrets, is_proxy_failure_refusal,
    is_proxy_response_refusal, lookup_recording, outgoing_body, outgoing_headers,
    record_completed_hop, record_observed_hop, record_recording_provenance, recorded_response_head,
    report_answered, report_proxy_failure_refusal, report_proxy_response_refusal,
};
use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay;
use crate::cdp::{ContinueRequest, Header, PausedId, PausedRequest};
use crate::live_run::LiveRun;
use crate::page_value::{
    Admission, Answered, DocumentJudgment, DocumentResponse, Kept, Navigation, NavigationGate,
    NavigationKind, ObservedResponse, Observer, PageValue, Permit, ResponseObserver, Sending,
};
use crate::placeholders::{HeaderPlaceholders, Placeholders};
use crate::proxy::{Opening, RunPowers, SessionProxy, TABLES};
use crate::sync::{AtomicBool, AtomicU64, AtomicUsize, Mutex, Ordering};

fn paused_request(
    url: &str,
    method: &str,
    req_headers: &[(&str, &str)],
    post_data: Option<&str>,
    resp_status: Option<i64>,
    resp_headers: Option<&[(&str, &str)]>,
) -> PausedRequest {
    let mut headers = Map::new();
    for (k, v) in req_headers {
        headers.insert((*k).to_owned(), Value::String((*v).to_owned()));
    }
    let response_headers = resp_headers.map(|list| {
        list.iter()
            .map(|(name, value)| fetch::HeaderEntry {
                name: (*name).to_owned(),
                value: (*value).to_owned(),
            })
            .collect()
    });
    let event = fetch::RequestPausedEvent {
        request_id: "req-1".to_owned(),
        request: network::Request {
            url: url.to_owned(),
            url_fragment: None,
            method: method.to_owned(),
            headers,
            post_data: post_data.map(str::to_owned),
            has_post_data: post_data.map(|_| true),
            post_data_entries: None,
            mixed_content_type: None,
            initial_priority: network::ResourcePriority::High,
            referrer_policy: network::RequestReferrerPolicy::StrictOriginWhenCrossOrigin,
            is_link_preload: None,
            trust_token_params: None,
            is_same_site: None,
            is_ad_related: None,
        },
        frame_id: replay::FRAME.to_owned(),
        resource_type: network::ResourceType::Document,
        response_error_reason: None,
        response_status_code: resp_status,
        response_status_text: None,
        response_headers,
        network_id: Some("net-1".to_owned()),
        redirected_request_id: None,
    };
    PausedRequest::of(event)
}

fn empty_continue() -> ContinueRequest {
    ContinueRequest {
        id: PausedId::new("req-1".to_owned()),
        url: None,
        method: None,
        post_data: None,
        headers: None,
        intercept_response: false,
    }
}

#[derive(Debug)]
struct FakeCapture {
    next_seq: AtomicU64,
    captured: Mutex<Vec<(CacheRequest, ResponseHead, Bytes, bool)>>,
}

impl FakeCapture {
    fn new() -> Self {
        Self {
            next_seq: AtomicU64::new(1),
            captured: Mutex::new(Vec::new()),
        }
    }
}

impl Capture for FakeCapture {
    fn capture(
        &self,
        request: CacheRequest,
        head: ResponseHead,
        body: Bytes,
        truncated: bool,
        _now: SystemTime,
    ) -> Capturing<'_> {
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel);
        self.captured.lock().push((request, head, body, truncated));
        Box::pin(std::future::ready(seq))
    }

    fn mark_truncated(&self, _sequence: u64) {}
}

#[derive(Debug)]
struct RecordingObserver {
    seen: Mutex<Vec<(ResponseHead, Vec<u8>, bool)>>,
}

#[derive(Debug)]
struct SharedObserver(Arc<RecordingObserver>);

impl ResponseObserver for SharedObserver {
    fn kept(&self) -> Kept {
        Kept {
            urls: Vec::new(),
            byte_cap: 0,
        }
    }

    fn on_response(&self, _response: &ObservedResponse<'_>, _body: Option<&[u8]>) {}

    fn on_page_request(
        &self,
        _request: &CacheRequest,
        head: &ResponseHead,
        body: &[u8],
        truncated: bool,
    ) {
        self.0
            .seen
            .lock()
            .push((head.clone(), body.to_vec(), truncated));
    }
}

#[derive(Debug)]
struct CountingGate {
    admits: AtomicUsize,
    active_permits: Arc<AtomicUsize>,
    answered: Mutex<Vec<(String, Duration)>>,
}

#[derive(Debug)]
struct SharedGate(Arc<CountingGate>);

impl CountingGate {
    fn new() -> Self {
        Self {
            admits: AtomicUsize::new(0),
            active_permits: Arc::new(AtomicUsize::new(0)),
            answered: Mutex::new(Vec::new()),
        }
    }
}

impl NavigationGate for SharedGate {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        self.0.admits.fetch_add(1, Ordering::AcqRel);
        let active = Arc::clone(&self.0.active_permits);
        active.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move {
            Ok(Permit::new(move || {
                active.fetch_sub(1, Ordering::AcqRel);
            }))
        })
    }

    fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
        Box::pin(async {})
    }

    fn answered<'a>(&'a self, url: &'a str, latency: Duration) -> Answered<'a> {
        self.0.answered.lock().push((url.to_owned(), latency));
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(async { Ok(()) })
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

async fn open_proxy_for_test(
    env: &TestEnv,
    live: &LiveRun,
    politeness_path: std::path::PathBuf,
    store_owner: &Arc<TaskOwner>,
    concurrency: u64,
) -> Arc<SessionProxy> {
    let home = Home::new(env.home().to_path_buf());
    let audit = Arc::new(goodfetch_engine::audit::AuditLog::of(
        &home,
        None,
        Arc::clone(store_owner),
    ));
    let secrets = Secrets::new(
        Carried {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home,
            entropy: live.run.entropy.fork().await,
        },
        audit,
        Arc::clone(store_owner),
        live.run.identity.clock(),
    );
    let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path: politeness_path,
        options: PolitenessOptions::default(),
        tables: vec![TABLES],
        holder_gone: |_, _| false,
        engine: "hop-steps-unit".to_owned(),
        clock: live.run.identity.clock(),
        secrets,
        owner: store_owner.part("hop-steps politeness"),
    }));
    let politeness = RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: live.run.identity.id().to_string(),
        epoch: 1,
        folder: live.run.identity.folder().to_owned(),
        admits: false,
        on_storage_failures: Box::new(|_, _| {}),
        on_store_degraded: None,
        owner: live.run.identity.owner().state_owner(),
    });
    let powers = RunPowers {
        identity: live.run.identity.clone(),
        secrets: live.run.keys.secrets().clone(),
        politeness,
        charging: live.run.charging.clone(),
        refusals: live.run.engine.refusals(),
        plugins: Arc::clone(&live.run.plugins),
    };
    let raw = json!({
        "proxy": { "server": "http://127.0.0.1:3128" },
        "politeness": { "delegation": false, "proxy": { "concurrency": concurrency } },
    });
    let Value::Object(map) = raw else {
        unreachable!("settings object");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap(),
        ..Layers::default()
    };
    let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let opening = Opening {
        session: &SessionId("s-hop-steps".to_owned()),
        ordinal: 1,
        currencies: &[],
        proxy_kind: None,
    };
    Arc::new(
        SessionProxy::open(&settings, &powers, &opening)
            .await
            .unwrap()
            .expect("SessionProxy opens"),
    )
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test fixture directory setup and provenance assertion read"
)]
fn recording_provenance_skips_when_off_and_matches_when_on() {
    let env = TestEnv::new();
    let off_dir = env.home().join("run-off");
    let on_dir = env.home().join("run-on");
    std::fs::create_dir_all(&off_dir).unwrap();
    std::fs::create_dir_all(&on_dir).unwrap();

    runtime().block_on(async {
        let (live, engine) = LiveRun::start(&env).await;
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mask = live.run.keys.secrets().mask().clone();

        let work = CountedWork::default();
        let trace_off = RunTrace::new(
            Arc::clone(&owner),
            &off_dir,
            mask.clone(),
            work.clone(),
            false,
        );
        let recorded_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let page_id = PageId("page-42".to_owned());

        record_recording_provenance(
            &trace_off,
            "GET",
            "https://example.test/item",
            200,
            Some(recorded_at),
            Some(&page_id),
        )
        .await;
        assert!(
            !off_dir.join(RUN_TRACE_PROVENANCE).exists(),
            "provenance.log=false must not open or write provenance.jsonl"
        );
        assert_eq!(work.read(Row::RunTraceFormattingOff), 0);

        let trace_on = RunTrace::new(
            Arc::clone(&owner),
            &on_dir,
            mask,
            CountedWork::default(),
            true,
        );
        record_recording_provenance(
            &trace_on,
            "GET",
            "https://example.test/page",
            200,
            Some(recorded_at),
            Some(&page_id),
        )
        .await;
        record_recording_provenance(
            &trace_on,
            "POST",
            "https://example.test/fetch",
            201,
            None,
            None,
        )
        .await;
        owner.stop().await;

        drop(live);
        engine.await;
    });

    let raw = std::fs::read_to_string(on_dir.join(RUN_TRACE_PROVENANCE)).unwrap();
    let lines: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["action"], "response_recording");
    assert_eq!(lines[0]["method"], "GET");
    assert_eq!(lines[0]["url"], "https://example.test/page");
    assert_eq!(lines[0]["status"], 200);
    assert_eq!(lines[0]["page_id"], "page-42");
    assert_eq!(lines[0]["origin"]["kind"], "response_recording");
    assert!(lines[0]["origin"]["recorded_at"].is_string());

    assert_eq!(lines[1]["action"], "response_recording");
    assert_eq!(lines[1]["method"], "POST");
    assert_eq!(lines[1]["url"], "https://example.test/fetch");
    assert_eq!(lines[1]["status"], 201);
    assert!(lines[1].get("page_id").is_none());
    assert_eq!(lines[1]["origin"]["kind"], "response_recording");
    assert!(lines[1]["origin"].get("recorded_at").is_none());
}

#[test]
fn classify_recording_source_handles_recorded_cut_miss_and_passthrough() {
    let served = Arc::new(Served {
        head: ResponseHead {
            status: 200,
            headers: vec![("content-length".to_owned(), "100".to_owned())],
        },
        body: Bytes::from_static(b"partial-body"),
    });
    let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    match classify_recording_source(Source::Recorded {
        served: Arc::clone(&served),
        recorded_at: Some(at),
    }) {
        Ok(RecordingLookup::Recorded {
            served: got,
            recorded_at,
        }) => {
            assert_eq!(got.head.status, 200);
            assert_eq!(recorded_at, Some(at));
        }
        _ => panic!("expected RecordingLookup::Recorded"),
    }

    match classify_recording_source(Source::RecordedCut(Arc::clone(&served))) {
        Ok(RecordingLookup::RecordedCut {
            received, expected, ..
        }) => {
            assert_eq!(received, 12);
            assert_eq!(expected, Some(100));
        }
        _ => panic!("expected RecordingLookup::RecordedCut"),
    }

    let miss = NotRecorded {
        method: "GET".to_owned(),
        url: "https://example.test/missing".to_owned(),
        recording: "fixture.warc".to_owned(),
        nearest: vec![],
    };
    match classify_recording_source(Source::NotRecorded(miss)) {
        Ok(RecordingLookup::NotRecorded(error)) => {
            assert_eq!(error.code(), RESPONSE_NOT_RECORDED.name);
        }
        _ => panic!("expected RecordingLookup::NotRecorded"),
    }

    assert!(matches!(
        classify_recording_source(Source::Network),
        Err(Source::Network)
    ));
}

#[test]
fn outgoing_capture_and_mode_record_strip_headers_unless_truncated() {
    runtime().block_on(async {
        let paused = paused_request(
            "https://example.test/submit",
            "POST",
            &[("Accept", "application/json")],
            Some("fallback"),
            None,
            None,
        );
        let mut command = empty_continue();
        command.headers = Some(vec![Header {
            name: "X-Custom".to_owned(),
            value: "1".to_owned(),
        }]);
        command.post_data = Some(BASE64.encode(b"override-body"));

        assert_eq!(
            outgoing_headers(&paused, &command),
            vec![("X-Custom".to_owned(), "1".to_owned())]
        );
        assert_eq!(
            outgoing_body(&paused, &command, "https://example.test/submit").unwrap(),
            b"override-body"
        );
        let captured_req =
            capture_outgoing_request(&paused, "POST", "https://example.test/submit", &command)
                .expect("valid URL captures CacheRequest");
        let expected_req = CacheRequest::new(
            "POST",
            &url::Url::parse("https://example.test/submit").unwrap(),
            &[("X-Custom".to_owned(), "1".to_owned())],
            Bytes::from_static(b"override-body"),
        );
        assert_eq!(captured_req, expected_req);

        command.post_data = Some("!!!not-base64!!!".to_owned());
        assert!(outgoing_body(&paused, &command, "https://example.test/submit").is_err());

        let capture = Arc::new(FakeCapture::new());
        let source = ResponseSource::default().capturing(Arc::clone(&capture) as Arc<dyn Capture>);
        let caching = Caching::of(
            source,
            "tester",
            RunId::parse("run-hop-steps-cap").unwrap(),
            Clock::system(),
        )
        .expect("capture source creates Caching");

        let raw_head = ResponseHead {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "text/html".to_owned()),
                ("Content-Encoding".to_owned(), "gzip".to_owned()),
                ("x-extra".to_owned(), "first".to_owned()),
                ("CONTENT-LENGTH".to_owned(), "999".to_owned()),
                ("x-extra".to_owned(), "second".to_owned()),
            ],
        };
        let decoded_headers = vec![
            ("content-type".to_owned(), "text/html".to_owned()),
            ("x-extra".to_owned(), "first".to_owned()),
            ("x-extra".to_owned(), "second".to_owned()),
        ];
        let stripped = recorded_response_head(raw_head.clone(), false);
        assert_eq!(stripped.headers, decoded_headers);
        let kept = recorded_response_head(raw_head.clone(), true);
        assert_eq!(kept, raw_head);

        let observer_inner = Arc::new(RecordingObserver {
            seen: Mutex::new(Vec::new()),
        });
        let observer = Observer::new(SharedObserver(Arc::clone(&observer_inner)));
        let seq1 = record_observed_hop(
            Some(&caching),
            Some(&observer),
            captured_req.clone(),
            raw_head.clone(),
            b"decoded-html",
            false,
        )
        .await;
        assert_eq!(seq1, Some(1));

        let seq2 = record_completed_hop(
            &caching,
            captured_req.clone(),
            raw_head,
            Bytes::from_static(b"partial"),
            true,
        )
        .await;
        assert_eq!(seq2, Some(2));

        let non_rec_err =
            lookup_recording(&caching, &captured_req, None, "https://example.test/submit").await;
        assert!(non_rec_err.is_err());

        let seen = observer_inner.seen.lock();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.headers, decoded_headers);
        assert_eq!(seen[0].1, b"decoded-html");
        assert!(!seen[0].2);
        drop(seen);

        let recorded = capture.captured.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].1.headers, decoded_headers);
        assert!(!recorded[0].3);
        assert_eq!(recorded[1].1, kept);
        assert!(recorded[1].3);
    });
}

#[test]
fn admit_live_hop_rolls_back_permits_on_proxy_failure_and_lease_expiry() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let failing_proxy =
            open_proxy_for_test(&env, &live, env.home().to_path_buf(), &store_owner, 1).await;
        let working_proxy = open_proxy_for_test(
            &env,
            &live,
            env.home().join("politeness-hop-ok.sqlite"),
            &store_owner,
            1,
        )
        .await;

        let run_case = async {
            let nav = Navigation {
                url: "http://example.test/page".to_owned(),
                method: "GET".to_owned(),
                kind: NavigationKind::Request,
            };

            // 1. Proxy failure immediately drops the acquired site Permit.
            let gate = Arc::new(CountingGate::new());
            let ((connection, _conn_driver), _played) = replay::connected();
            let driver = PageDriver::played(connection)
                .with_value(
                    PageValue::gate_only(SharedGate(Arc::clone(&gate))),
                    live.run.identity.clock(),
                )
                .with_proxy(Arc::clone(&failing_proxy));
            let before_proxy_ran = AtomicBool::new(false);
            let res = admit_live_hop(
                &driver,
                Some(&nav),
                &nav.url,
                || before_proxy_ran.store(true, Ordering::Release),
                || Ok::<(), Infallible>(()),
            )
            .await;
            match res {
                Err(HopAdmissionError::Proxy(err)) => {
                    assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
                }
                _ => panic!("expected proxy admission failure"),
            }
            assert!(before_proxy_ran.load(Ordering::Acquire));
            assert_eq!(gate.admits.load(Ordering::Acquire), 1);
            assert_eq!(
                gate.active_permits.load(Ordering::Acquire),
                0,
                "site gate Permit must be dropped immediately on proxy failure"
            );

            // 2. Lease expiry before gate prevents gate admission.
            let gate2 = Arc::new(CountingGate::new());
            let ((connection2, _conn_driver2), _played2) = replay::connected();
            let driver2 = PageDriver::played(connection2)
                .with_value(
                    PageValue::gate_only(SharedGate(Arc::clone(&gate2))),
                    live.run.identity.clock(),
                )
                .with_proxy(Arc::clone(&working_proxy));
            let lease_err =
                || crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page);
            let res = admit_live_hop(
                &driver2,
                Some(&nav),
                &nav.url,
                || panic!("before_proxy must not run when initial lease fails"),
                || Err(lease_err()),
            )
            .await;
            assert!(
                matches!(res, Err(HopAdmissionError::Lease(ref e)) if e.code() == CALL_CANCELLED.name)
            );
            assert_eq!(gate2.admits.load(Ordering::Acquire), 0);

            // 3. Lease expiry after gate (before proxy) drops site Permit and skips proxy.
            let calls = AtomicUsize::new(0);
            let res = admit_live_hop(
                &driver2,
                Some(&nav),
                &nav.url,
                || panic!("before_proxy must not run when post-gate lease fails"),
                || {
                    if calls.fetch_add(1, Ordering::AcqRel) == 1 {
                        Err(lease_err())
                    } else {
                        Ok(())
                    }
                },
            )
            .await;
            assert!(matches!(res, Err(HopAdmissionError::Lease(_))));
            assert_eq!(gate2.active_permits.load(Ordering::Acquire), 0);

            // 4. Lease expiry after proxy drops BOTH site and proxy Permits (concurrency: 1 stays free).
            let calls = AtomicUsize::new(0);
            let res = admit_live_hop(
                &driver2,
                Some(&nav),
                &nav.url,
                || {},
                || {
                    if calls.fetch_add(1, Ordering::AcqRel) == 2 {
                        Err(lease_err())
                    } else {
                        Ok(())
                    }
                },
            )
            .await;
            assert!(matches!(res, Err(HopAdmissionError::Lease(_))));
            assert_eq!(gate2.active_permits.load(Ordering::Acquire), 0);

            // 5. Happy path acquires both Permits (proving proxy slot was released in step 4).
            let mut admitted = admit_live_hop(
                &driver2,
                Some(&nav),
                &nav.url,
                || {},
                || Ok::<(), Infallible>(()),
            )
            .await
            .ok()
            .expect("both permits must succeed after rollback freed concurrency slot");
            assert!(admitted.site.is_some());
            assert!(admitted.proxy.is_some());
            assert_eq!(gate2.active_permits.load(Ordering::Acquire), 1);
            admitted.release();
            assert_eq!(gate2.active_permits.load(Ordering::Acquire), 0);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        store_owner.stop().await;
        drop(live);
        engine.await;
    });
}

#[test]
fn latency_and_proxy_refusal_reporting_cover_status_and_network_failure() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let proxy = open_proxy_for_test(
            &env,
            &live,
            env.home().join("politeness-hop-refusal.sqlite"),
            &store_owner,
            2,
        )
        .await;

        let run_case = async {
            let clock = live.run.identity.clock();
            let gate = Arc::new(CountingGate::new());
            let ((connection, _conn_driver), _played) = replay::connected();
            let driver = PageDriver::played(connection)
                .with_value(PageValue::gate_only(SharedGate(Arc::clone(&gate))), clock)
                .with_proxy(Arc::clone(&proxy));

            // Send-to-response latency measurement with paused Clock.
            let sent = capture_sent_at(&driver, driver.clock());
            assert!(sent.is_some());
            tokio::time::advance(Duration::from_millis(42)).await;
            report_answered(&driver, driver.clock(), "http://example.test/a", sent).await;
            report_answered(&driver, driver.clock(), "http://example.test/none", None).await;
            {
                let recorded = gate.answered.lock();
                assert_eq!(recorded.len(), 1);
                assert_eq!(recorded[0].0, "http://example.test/a");
                assert_eq!(recorded[0].1, Duration::from_millis(42));
            }

            // Proxy refusal on response headers/status vs normal site 200.
            let ok_paused = paused_request(
                "http://example.test/ok",
                "GET",
                &[],
                None,
                Some(200),
                Some(&[("content-type", "text/plain")]),
            );
            assert!(!is_proxy_response_refusal(
                &driver,
                "http://example.test/ok",
                &ok_paused,
                200
            ));
            let took_on_200 = AtomicBool::new(false);
            assert!(
                !report_proxy_response_refusal(
                    &driver,
                    "http://example.test/ok",
                    &ok_paused,
                    200,
                    || {
                        took_on_200.store(true, Ordering::Release);
                        None
                    }
                )
                .await
            );
            assert!(!took_on_200.load(Ordering::Acquire));

            let refused_paused = paused_request(
                "http://example.test/refused",
                "GET",
                &[],
                None,
                Some(429),
                Some(&[("proxy-status", "squid; error=http_request_denied")]),
            );
            assert!(is_proxy_response_refusal(
                &driver,
                "http://example.test/refused",
                &refused_paused,
                429
            ));
            let mut permit = driver
                .proxy_permit("http://example.test/refused")
                .await
                .unwrap();
            assert!(permit.is_some());
            assert!(
                report_proxy_response_refusal(
                    &driver,
                    "http://example.test/refused",
                    &refused_paused,
                    429,
                    || permit.take()
                )
                .await
            );
            assert!(permit.is_none());

            // Pre-response network failure classification & reporting.
            assert!(!is_proxy_failure_refusal(
                &driver,
                "http://example.test/net",
                &NetError::Aborted
            ));
            assert!(is_proxy_failure_refusal(
                &driver,
                "http://example.test/net",
                &NetError::TunnelRefused
            ));
            let permit2 = driver
                .proxy_permit("http://example.test/net")
                .await
                .unwrap();
            assert!(
                report_proxy_failure_refusal(
                    &driver,
                    "http://example.test/net",
                    &NetError::TunnelRefused,
                    permit2
                )
                .await
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        store_owner.stop().await;
        drop(live);
        engine.await;
    });
}

#[test]
fn step_seven_secrets_enforce_domains_and_roll_back_permits() {
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let run_case = async {
            let raw = json!({
                "secrets": {
                    "placeholders": {
                        "api_token": {
                            "reference": "env:GOODFETCH_HOP_STEPS_MISSING_SECRET_XYZ",
                            "domains": ["allowed.test"],
                        }
                    }
                }
            });
            let Value::Object(map) = raw else {
                unreachable!("settings object");
            };
            let layers = Layers {
                run: Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap(),
                ..Layers::default()
            };
            let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();

            let secret_headers = BTreeMap::from([(
                "Authorization".to_owned(),
                SecretHeader::Value {
                    placeholder: "api_token".to_owned(),
                    prefix: Some("Bearer ".to_owned()),
                },
            )]);
            let header_placeholders = HeaderPlaceholders::bind(
                (&live.run.identity, &live.run.keys),
                Some(&settings),
                &secret_headers,
            )
            .unwrap()
            .expect("header placeholders bind");
            let params = PageRequestParams {
                page_id: PageId("p-1".to_owned()),
                url: "https://allowed.test/api".to_owned(),
                method: None,
                headers: None,
                secret_headers: Some(secret_headers),
                post_data: None,
                json_secrets: None,
                max_redirects: None,
            };
            let placeholders =
                Placeholders::bind((&live.run.identity, &live.run.keys), Some(&settings), &params)
                    .unwrap()
                    .expect("placeholders bind");

            let ((connection, _conn_driver), _played) = replay::connected();
            let driver = PageDriver::played(connection);

            // Domain check refuses off-domain URL for both Placeholders and HeaderPlaceholders.
            let err = admit_hop_secrets(
                &driver,
                "https://other.test/api",
                HopSecrets::Placeholders {
                    placeholders: &placeholders,
                    carries_body: false,
                },
            )
            .expect_err("off-domain placeholder must fail");
            assert_eq!(err.code(), SECRET_DOMAIN_NOT_ALLOWED.name);

            let err = admit_replay_redirect_secrets(
                "https://other.test/api",
                HopSecrets::Placeholders {
                    placeholders: &placeholders,
                    carries_body: false,
                },
            )
            .expect_err("off-domain replay redirect must fail");
            assert_eq!(err.code(), SECRET_DOMAIN_NOT_ALLOWED.name);

            let err = admit_hop_secrets(
                &driver,
                "https://other.test/api",
                HopSecrets::Headers {
                    placeholders: &header_placeholders,
                    drop_authorization: false,
                },
            )
            .expect_err("off-domain header placeholder without drop_authorization must fail");
            assert_eq!(err.code(), SECRET_DOMAIN_NOT_ALLOWED.name);

            // Cross-origin redirect with drop_authorization=true allows hop and strips Authorization.
            admit_hop_secrets(
                &driver,
                "https://other.test/api",
                HopSecrets::Headers {
                    placeholders: &header_placeholders,
                    drop_authorization: true,
                },
            )
            .expect("drop_authorization allows cross-origin redirect");

            // Rollback fires on resolution refusal (env var absent -> secret_unavailable).
            let paused = paused_request(
                "https://allowed.test/api",
                "GET",
                &[("Authorization", "Bearer old")],
                None,
                None,
                None,
            );
            let mut command = empty_continue();
            let rolled_back = AtomicBool::new(false);
            let err = admit_and_fill_admitted_hop_secrets(
                &driver,
                "https://allowed.test/api",
                &paused,
                &mut command,
                HopSecrets::Placeholders {
                    placeholders: &placeholders,
                    carries_body: false,
                },
                || rolled_back.store(true, Ordering::Release),
            )
            .await
            .expect_err("missing env secret must refuse");
            assert_eq!(err.code(), SECRET_UNAVAILABLE.name);
            assert!(rolled_back.load(Ordering::Acquire));

            // Rollback fires on post-fill Lease expiry (drop_authorization=true succeeds fill, then lease fails).
            let mut command2 = empty_continue();
            let rolled_back2 = AtomicBool::new(false);
            let lease_err =
                || crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page);
            let res = fill_admitted_hop_secrets(
                "https://other.test/api",
                &paused,
                &mut command2,
                HopSecrets::Headers {
                    placeholders: &header_placeholders,
                    drop_authorization: true,
                },
                || rolled_back2.store(true, Ordering::Release),
                || Err(lease_err()),
            )
            .await;
            assert!(
                matches!(res, Err(HopSecretFillError::Lease(ref e)) if e.code() == CALL_CANCELLED.name)
            );
            assert!(rolled_back2.load(Ordering::Acquire));
            assert!(
                command2.headers.as_ref().is_some_and(Vec::is_empty),
                "drop_authorization=true must strip carried Authorization header"
            );

            // Untrusted browser (other_code_may_read) refuses Placeholders via admit_hop_secrets.
            let _other_code = driver.attach_other_code();
            let err = admit_hop_secrets(
                &driver,
                "https://allowed.test/api",
                HopSecrets::Placeholders {
                    placeholders: &placeholders,
                    carries_body: false,
                },
            )
            .expect_err("untrusted browser must refuse secret");
            assert_eq!(err.code(), SECRET_INPUT_REFUSED.name);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        drop(live);
        engine.await;
    });
}
