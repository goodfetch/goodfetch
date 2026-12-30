//! Cancel-safety tests for [`SitePreferences::read_robots_txt`] through its
//! public interface.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::robots_txt::{Answer, Copied, Copies, Fetch, Fetched};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::runs::RunParts;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::run::RunId;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use url::Url;

use super::{RobotsTxtCopies, SitePreferences};

static CAPTURE_RUN: Operation = Operation {
    name: "test.capture_run",
    description: "Test-only run capture",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: PROTOCOL_VERSION,
};

struct LiveRun {
    parts: RunParts,
    _env: goodfetch_test_support::TestEnv,
    writer: goodfetch_engine::transport::ConnectionWriter,
    lines: tokio::io::Lines<tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>>,
    server: tokio::task::JoinHandle<()>,
}

impl LiveRun {
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs an in-memory engine task on the test runtime"
    )]
    #[expect(
        clippy::disallowed_types,
        reason = "test fixture captures RunParts once across a oneshot channel"
    )]
    async fn start() -> Self {
        let env = goodfetch_test_support::TestEnv::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let slot = Arc::new(std::sync::Mutex::new(Some(tx)));
        let capture = Contribution::new("test").with_handler(Handler::new(
            &CAPTURE_RUN,
            move |_: Value, context: CallContext| {
                let slot = Arc::clone(&slot);
                async move {
                    let parts = context
                        .runs()
                        .live(RunId::parse("cancel-run").unwrap())
                        .await
                        .expect("live run");
                    if let Some(tx) = slot.lock().unwrap().take() {
                        let _ = tx.send(parts);
                    }
                    Ok::<Value, CallError>(json!({ "ok": true }))
                }
            },
        ));
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(capture);
        let engine = Engine::new(identity, &composition).unwrap();
        let dependencies = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(env.home().to_path_buf()),
            clock: Clock::system(),
            entropy: Entropy::seeded(1),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let server = tokio::spawn(async move {
            engine
                .run_attached(Network::InMemory(network), dependencies)
                .await
                .unwrap();
        });

        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = tokio::io::BufReader::new(reader).lines();
        for msg in [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": "1.4.0",
                },
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "run.start",
                "params": { "run_id": "cancel-run" },
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "test.capture_run",
                "params": {},
            }),
        ] {
            let mut bytes = serde_json::to_vec(&msg).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
            writer.flush().await.unwrap();
            let line = lines.next_line().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert!(reply.get("result").is_some(), "{reply}");
        }
        let parts = rx.await.unwrap();
        Self {
            parts,
            _env: env,
            writer,
            lines,
            server,
        }
    }

    async fn finish(mut self) {
        drop(self.parts);
        let mut bytes = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "run.finish",
            "params": { "run_id": "cancel-run" },
        }))
        .unwrap();
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await.unwrap();
        self.writer.flush().await.unwrap();
        let line = self.lines.next_line().await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(reply.get("result").is_some(), "{reply}");
        drop(self.writer);
        drop(self.lines);
        self.server.await.unwrap();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test reads the Run's Provenance file to verify written entries"
)]
fn robots_txt_provenance_count(run_folder: &std::path::Path) -> usize {
    let path = run_folder.join(RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0;
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["action"] == json!("robots_txt"))
        .count()
}

/// A [`Copies`] double whose [`Copies::copy`] resolves synchronously on the
/// first poll to `Fetched::Unavailable`, so a single poll of
/// [`SitePreferences::read_robots_txt`] advances directly into
/// `trace.provenance(...).await`.
#[derive(Debug)]
struct ReadyUnavailable;

impl Copies for ReadyUnavailable {
    fn copy<'a>(&'a self, _location: &'a Url, _fetch: Fetch<'a>) -> Copied<'a> {
        Box::pin(std::future::ready(Arc::new(Fetched::Unavailable(
            "still redirecting after the 5-redirect limit".to_owned(),
        ))))
    }
}

/// Dropping [`SitePreferences::read_robots_txt`] while its `unavailable`
/// Provenance write is still pending unmarks the origin so a subsequent read
/// still records it, whereas a completed read keeps the origin marked and
/// avoids duplicates.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives a single poll and drop on the test runtime"
)]
#[tokio::test]
async fn dropping_read_robots_txt_mid_provenance_unmarks_origin_for_next_read() {
    let live = LiveRun::start().await;
    assert!(live.parts.trace.logs_provenance());
    let preferences = SitePreferences::of(live.parts.identity.settings().unwrap().resolved());
    let copies = RobotsTxtCopies::of(&live.parts.identity, &live.parts.own_robots_txt);
    copies.share(|| Arc::new(ReadyUnavailable));
    let url = Url::parse("https://redirecting.example.test/page").unwrap();

    // Poll once: `ReadyUnavailable` resolves immediately, `read_robots_txt`
    // marks the origin and suspends inside `trace.provenance(...).await`.
    // Dropping the future then must unmark the origin.
    {
        let mut first =
            pin!(
                preferences.read_robots_txt(&copies, &live.parts.trace, &url, |_| async {
                    Answer::Response {
                        status: 302,
                        body: Vec::new(),
                    }
                },)
            );
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(first.as_mut().poll(&mut cx), Poll::Pending),
            "first poll should suspend inside trace.provenance"
        );
    }

    // Flush the trace writer actor in FIFO order before checking the file.
    live.parts
        .trace
        .provenance(json!({ "action": "after_drop" }))
        .await
        .unwrap();
    let count_after_drop = robots_txt_provenance_count(live.parts.identity.folder());

    // A second read must still record the unavailable Provenance entry because
    // dropping the first future unmarked the origin.
    let second = preferences
        .read_robots_txt(&copies, &live.parts.trace, &url, |_| async {
            Answer::Response {
                status: 302,
                body: Vec::new(),
            }
        })
        .await;
    assert!(second.is_some());
    let count_after_second = robots_txt_provenance_count(live.parts.identity.folder());
    assert_eq!(count_after_second, count_after_drop + 1);

    // Once the second read completes, the origin stays marked so a third read
    // does not write another duplicate entry.
    let third = preferences
        .read_robots_txt(&copies, &live.parts.trace, &url, |_| async {
            Answer::Response {
                status: 302,
                body: Vec::new(),
            }
        })
        .await;
    assert!(third.is_some());
    let count_after_third = robots_txt_provenance_count(live.parts.identity.folder());
    assert_eq!(count_after_third, count_after_second);

    live.finish().await;
}

/// Builds a [`SitePreferences`] from JSON settings for unit testing `judged`.
fn preferences_of(site_preferences: &Value) -> SitePreferences {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::settings::SettingsLayer;

    let Value::Object(given) = json!({ "site_preferences": site_preferences }) else {
        unreachable!("a JSON object");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &given, Product::Foxhound).unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    SitePreferences::of(&resolved)
}

fn reading_of(robots: &[u8]) -> super::Reading {
    super::Reading {
        location: Url::parse("https://example.test/robots.txt").unwrap(),
        copy: Arc::new(Fetched::File(goodfetch_engine::robots_txt::parse(robots))),
        fetched: None,
    }
}

/// `User-agent: __usage_ai-training` disallows `Purpose::AiTrain` with
/// `RefusedBy::UseSignals` when `respect_use_signals` is on, while leaving
/// `Purpose::Search`, `Purpose::AiInput`, `Purpose::Collect`, and
/// `respect_use_signals: false` unaffected, and never falling back to `*`.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SitePreferences::judged in unit tests"
)]
#[tokio::test]
async fn usage_ai_training_group_refuses_only_ai_train_when_use_signals_respected() {
    let reading = reading_of(
        b"User-agent: *\nAllow: /\n\n\
          User-agent: __usage_ai-training\nDisallow: /articles/\nAllow: /articles/open\n",
    );
    let disallowed = Url::parse("https://example.test/articles/1").unwrap();
    let allowed = Url::parse("https://example.test/articles/open").unwrap();
    let no_tdmrep = |_url: Url| async {
        Answer::Response {
            status: 404,
            body: Vec::new(),
        }
    };

    // AiTrain + respect_use_signals: true (even with respect_robots_txt: false) refuses /articles/1.
    let ai_train = preferences_of(&json!({
        "respect_robots_txt": false,
        "respect_use_signals": true,
        "purpose": "ai-train",
    }));
    let err = ai_train
        .judged(
            super::Request::CrawlRequest,
            &disallowed,
            Some(&reading),
            no_tdmrep,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, super::NotAllowed::Refused(ref r) if r.by == super::RefusedBy::UseSignals),
        "expected UseSignals refusal, got {err:?}"
    );
    assert!(
        ai_train
            .judged(
                super::Request::CrawlRequest,
                &allowed,
                Some(&reading),
                no_tdmrep
            )
            .await
            .is_ok()
    );

    // Search, AiInput, Collect are unaffected by __usage_ai-training.
    for purpose in ["search", "ai-input", "collect"] {
        let prefs = preferences_of(&json!({
            "respect_robots_txt": false,
            "respect_use_signals": true,
            "purpose": purpose,
        }));
        assert!(
            prefs
                .judged(
                    super::Request::CrawlRequest,
                    &disallowed,
                    Some(&reading),
                    no_tdmrep
                )
                .await
                .is_ok(),
            "purpose={purpose} should not be refused by __usage_ai-training"
        );
    }

    // respect_use_signals: false is unaffected.
    let off = preferences_of(&json!({
        "respect_robots_txt": false,
        "respect_use_signals": false,
        "purpose": "ai-train",
    }));
    assert!(
        off.judged(
            super::Request::CrawlRequest,
            &disallowed,
            Some(&reading),
            no_tdmrep
        )
        .await
        .is_ok()
    );

    // Must not fall back to `User-agent: *` when no `__usage_ai-training` group exists.
    let star_only = reading_of(b"User-agent: *\nDisallow: /\n");
    assert!(
        ai_train
            .judged(
                super::Request::CrawlRequest,
                &disallowed,
                Some(&star_only),
                no_tdmrep
            )
            .await
            .is_ok()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SitePreferences::judged and document_judged in unit tests"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test uses AtomicUsize to count origin signal-file fetches"
)]
#[tokio::test]
async fn tdmrep_page_zero_overrides_origin_file_and_header_zero_overrides_meta_one() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_counted_work::CountedWork;

    use crate::headers::Headers;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};
    use crate::use_signals::UseSignals;

    let prefs = preferences_of(&json!({
        "respect_robots_txt": false,
        "respect_use_signals": true,
        "purpose": "collect",
    }));
    let tdmrep_fetches = Arc::new(AtomicUsize::new(0));
    let fetch_tdmrep = {
        let fetches = Arc::clone(&tdmrep_fetches);
        move |_url: Url| {
            let fetches = Arc::clone(&fetches);
            async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Answer::Response {
                    status: 200,
                    body: br#"[{"location":"/catalog*","tdm-reservation":1}]"#.to_vec(),
                }
            }
        }
    };
    let reserved_url = Url::parse("https://example.test/catalog/1").unwrap();

    // Pre-fetch `judged` fetches and parses `tdmrep.json` once, deferring `1` refusal to
    // `document_judged` so page-level `tdm-reservation: 0` can override it.
    assert!(
        prefs
            .judged(
                super::Request::CrawlRequest,
                &reserved_url,
                None,
                fetch_tdmrep.clone()
            )
            .await
            .is_ok()
    );
    assert_eq!(tdmrep_fetches.load(Ordering::SeqCst), 1);

    // Without a page-level override, `document_judged` refuses via the cached parsed table.
    let err = prefs
        .document_judged(
            reserved_url.as_str(),
            &UseSignals::default(),
            None,
            fetch_tdmrep.clone(),
        )
        .await
        .unwrap_err();
    let super::NotAllowed::Refused(refusal) = err else {
        panic!("expected Refused, got {err:?}");
    };
    assert_eq!(refusal.by, super::RefusedBy::UseSignals);
    assert!(
        refusal.message.contains("tdmrep.json"),
        "{}",
        refusal.message
    );
    assert_eq!(tdmrep_fetches.load(Ordering::SeqCst), 1);

    // HTTP `tdm-reservation: 0` overrides origin `tdmrep.json` `1` and `<meta>` `1`.
    let zero_header: Headers = [("tdm-reservation", "0")].into_iter().collect();
    let work = CountedWork::default();
    let readers = UntouchedReaders::of(UntouchedDemand::default(), &work);
    let header_beats_meta = readers.markup_use_signals(
        UseSignals::of(&zero_header),
        r#"<!doctype html><html><head><meta name="tdm-reservation" content="1"></head><body></body></html>"#,
        &reserved_url,
        &work,
    );
    assert!(
        prefs
            .document_judged(
                reserved_url.as_str(),
                &header_beats_meta,
                None,
                fetch_tdmrep.clone()
            )
            .await
            .is_ok()
    );

    // `<meta name="tdm-reservation" content="0">` overrides origin `tdmrep.json` `1`.
    let meta_override = readers.markup_use_signals(
        UseSignals::default(),
        r#"<!doctype html><html><head><meta name="tdm-reservation" content="0"></head><body></body></html>"#,
        &reserved_url,
        &work,
    );
    assert!(
        prefs
            .document_judged(
                reserved_url.as_str(),
                &meta_override,
                None,
                fetch_tdmrep.clone()
            )
            .await
            .is_ok()
    );
    assert_eq!(tdmrep_fetches.load(Ordering::SeqCst), 1);
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SitePreferences::judged and document_judged in unit tests"
)]
#[tokio::test]
async fn robots_txt_content_usage_combines_with_http_content_usage_header_precedence() {
    use crate::use_signals::UseSignals;

    let prefs = preferences_of(&json!({
        "respect_robots_txt": false,
        "respect_use_signals": true,
        "purpose": "ai-train",
    }));
    let reading = reading_of(
        b"User-agent: *\n\
          Content-Usage: ai-use=n\n\
          Content-Usage: /open/ train-ai=y\n",
    );
    let no_file = |_url: Url| async {
        Answer::Response {
            status: 404,
            body: Vec::new(),
        }
    };
    let open_url = Url::parse("https://example.test/open/page").unwrap();
    let closed_url = Url::parse("https://example.test/closed").unwrap();

    assert!(
        prefs
            .judged(
                super::Request::CrawlRequest,
                &open_url,
                Some(&reading),
                no_file
            )
            .await
            .is_ok()
    );

    // Path-scoped robots.txt `Content-Usage: /open/ train-ai=y` permits `/open/page`.
    assert!(
        prefs
            .document_judged(open_url.as_str(), &UseSignals::default(), None, no_file)
            .await
            .is_ok()
    );
    // HTTP `Content-Usage: train-ai=n` overrides robots.txt `/open/ train-ai=y`.
    let http_refuse = UseSignals::of(&[("content-usage", "train-ai=n")].into_iter().collect());
    assert!(
        prefs
            .document_judged(open_url.as_str(), &http_refuse, None, no_file)
            .await
            .is_err()
    );
    // Uppercase `Train-AI=n` is ignored per RFC 9651.
    let uppercase_ignored =
        UseSignals::of(&[("content-usage", "Train-AI=n")].into_iter().collect());
    assert!(
        prefs
            .document_judged(open_url.as_str(), &uppercase_ignored, None, no_file)
            .await
            .is_ok()
    );
    // Group-wide `Content-Usage: ai-use=n` refuses `/closed` unless HTTP overrides with `train-ai=y`.
    let err = prefs
        .document_judged(closed_url.as_str(), &UseSignals::default(), None, no_file)
        .await
        .unwrap_err();
    let super::NotAllowed::Refused(refusal) = err else {
        panic!("expected Refused, got {err:?}");
    };
    assert_eq!(refusal.by, super::RefusedBy::UseSignals);
    assert!(
        refusal.message.contains("Content-Usage"),
        "{}",
        refusal.message
    );
    let http_allow = UseSignals::of(&[("content-usage", "train-ai=y")].into_iter().collect());
    assert!(
        prefs
            .document_judged(closed_url.as_str(), &http_allow, None, no_file)
            .await
            .is_ok()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SitePreferences::document_judged in unit tests"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test uses Mutex to record fetched tdmrep URLs"
)]
#[tokio::test]
async fn document_judged_fails_closed_on_tdmrep_json_depth_limit_and_strips_userinfo() {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::response_limits::LimitSetting;
    use goodfetch_protocol::settings::SettingsLayer;

    use crate::use_signals::UseSignals;

    let Value::Object(given) = json!({
        "site_preferences": {
            "respect_robots_txt": false,
            "respect_use_signals": true,
            "purpose": "collect",
        },
        "network": {
            "max_json_depth": 3,
        }
    }) else {
        unreachable!("a JSON object");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &given, Product::Foxhound).unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    let prefs = SitePreferences::of(&resolved);

    // Deeply nested tdmrep.json (depth 4 > limit 3) must fail closed in `document_judged`
    // even when reached without a prior `judged()` pre-fetch, and must request `/.well-known/tdmrep.json`
    // without userinfo.
    let fetched_urls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deep_body = br#"[{"location":"/","tdm-reservation":1,"nested":[[]]}]"#.to_vec();
    let err = prefs
        .document_judged(
            "https://alice:secret@deep.example.test/page?q=1#frag",
            &UseSignals::default(),
            None,
            {
                let urls = Arc::clone(&fetched_urls);
                let body = deep_body.clone();
                move |location: Url| {
                    let urls = Arc::clone(&urls);
                    let body = body.clone();
                    async move {
                        urls.lock().unwrap().push(location.to_string());
                        Answer::Response { status: 200, body }
                    }
                }
            },
        )
        .await
        .unwrap_err();
    let super::NotAllowed::PastALimit(exceeded) = err else {
        panic!("expected PastALimit, got {err:?}");
    };
    assert_eq!(exceeded.setting, LimitSetting::MaxJsonDepth);
    assert_eq!(exceeded.limit, 3);
    assert_eq!(
        *fetched_urls.lock().unwrap(),
        vec!["https://deep.example.test/.well-known/tdmrep.json".to_owned()]
    );
}

/// A [`Copies`] double backed by an in-memory map of pre-parsed robots.txt
/// copies, simulating [`RobotsTxtCopies`] without extra network requests.
#[derive(Debug)]
struct CachedCopies {
    copies: std::collections::HashMap<String, Arc<Fetched>>,
}

impl Copies for CachedCopies {
    fn copy<'a>(&'a self, location: &'a Url, _fetch: Fetch<'a>) -> Copied<'a> {
        let fetched = self
            .copies
            .get(location.as_str())
            .cloned()
            .unwrap_or_else(|| Arc::new(Fetched::NotFound(404)));
        Box::pin(std::future::ready(fetched))
    }
}

/// Populates `prefs`'s `robots_content_usage` LRU cache with
/// `MAX_ROBOTS_CONTENT_USAGE` refusing origins plus `overflow.example.test`
/// (returning `CachedCopies` holding every origin so evicted lookups never hit
/// the network).
async fn fill_robots_content_usage_and_evict_u1(
    prefs: &SitePreferences,
    live: &LiveRun,
) -> RobotsTxtCopies {
    use crate::use_signals::UseSignals;

    let no_file = |_url: Url| async {
        Answer::Response {
            status: 404,
            body: Vec::new(),
        }
    };
    let parsed_refusing = Arc::new(Fetched::File(goodfetch_engine::robots_txt::parse(
        b"User-agent: *\nContent-Usage: train-ai=n\n",
    )));
    let reading_for = |host: &str| super::Reading {
        location: Url::parse(&format!("https://{host}/robots.txt")).unwrap(),
        copy: Arc::clone(&parsed_refusing),
        fetched: None,
    };

    let mut stored_copies = std::collections::HashMap::new();
    for index in 0..super::MAX_ROBOTS_CONTENT_USAGE {
        let host = format!("u{index}.example.test");
        let origin_url = Url::parse(&format!("https://{host}/page")).unwrap();
        let reading = reading_for(&host);
        stored_copies.insert(reading.location().to_string(), Arc::clone(&parsed_refusing));
        assert!(
            prefs
                .judged(
                    super::Request::CrawlRequest,
                    &origin_url,
                    Some(&reading),
                    no_file,
                )
                .await
                .is_ok()
        );
    }

    let overflow_url = Url::parse("https://overflow.example.test/page").unwrap();
    let overflow_reading = reading_for("overflow.example.test");
    stored_copies.insert(
        overflow_reading.location().to_string(),
        Arc::clone(&parsed_refusing),
    );
    let copies = RobotsTxtCopies::of(&live.parts.identity, &live.parts.own_robots_txt);
    copies.share(|| {
        Arc::new(CachedCopies {
            copies: stored_copies,
        })
    });

    // Touch origin 0 so origin 1 becomes LRU, then insert overflow to evict origin 1.
    assert!(
        prefs
            .document_judged(
                "https://u0.example.test/page",
                &UseSignals::default(),
                Some(&copies),
                no_file,
            )
            .await
            .is_err()
    );
    assert!(
        prefs
            .judged(
                super::Request::CrawlRequest,
                &overflow_url,
                Some(&overflow_reading),
                no_file,
            )
            .await
            .is_ok()
    );
    copies
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SitePreferences::judged and document_judged for LRU eviction"
)]
#[tokio::test]
async fn robots_content_usage_cache_is_bounded_and_fails_closed_after_eviction() {
    use crate::use_signals::UseSignals;

    let live = LiveRun::start().await;
    let prefs = preferences_of(&json!({
        "respect_robots_txt": false,
        "respect_use_signals": true,
        "purpose": "ai-train",
    }));
    let copies = fill_robots_content_usage_and_evict_u1(&prefs, &live).await;

    {
        let cache = prefs.robots_content_usage.lock();
        assert_eq!(cache.entries.len(), super::MAX_ROBOTS_CONTENT_USAGE);
        assert!(cache.evicted);
        assert!(
            cache
                .entries
                .iter()
                .any(|(loc, _)| loc == "https://u0.example.test/robots.txt")
        );
        assert!(
            !cache
                .entries
                .iter()
                .any(|(loc, _)| loc == "https://u1.example.test/robots.txt")
        );
    }

    let no_file = |_url: Url| async {
        Answer::Response {
            status: 404,
            body: Vec::new(),
        }
    };
    assert!(
        prefs
            .document_judged(
                "https://u0.example.test/page",
                &UseSignals::default(),
                Some(&copies),
                no_file,
            )
            .await
            .is_err()
    );

    // Evicted origin 1 must STILL fail closed via `RobotsTxtCopies` without network fetches.
    let err = prefs
        .document_judged(
            "https://u1.example.test/page",
            &UseSignals::default(),
            Some(&copies),
            |location: Url| async move {
                assert_ne!(
                    location.path(),
                    "/robots.txt",
                    "evicted robots.txt must come from RobotsTxtCopies, not network: {location}"
                );
                Answer::Response {
                    status: 404,
                    body: Vec::new(),
                }
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        super::NotAllowed::Refused(super::Refusal {
            by: super::RefusedBy::UseSignals,
            ..
        })
    ));
    assert!(prefs.robots_content_usage.lock().entries.len() <= super::MAX_ROBOTS_CONTENT_USAGE);

    live.finish().await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SitePreferences::document_judged for RSL URL normalization"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test uses Mutex to record fetched RSL URLs"
)]
#[tokio::test]
async fn document_judged_normalizes_rsl_urls_and_ignores_non_http_schemes() {
    use goodfetch_counted_work::CountedWork;

    use crate::headers::Headers;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};
    use crate::use_signals::UseSignals;

    let prefs = preferences_of(&json!({
        "respect_robots_txt": false,
        "respect_use_signals": true,
        "purpose": "ai-train",
    }));
    let page_url = Url::parse("https://example.test/article").unwrap();
    let work = CountedWork::default();
    let readers = UntouchedReaders::of(UntouchedDemand::default(), &work);

    // Non-HTTP `<link rel="license">` URLs must be ignored without invoking `fetch`.
    for non_http in [
        "ftp://example.test/license.xml",
        "file:///etc/hosts",
        "data:application/rsl+xml,<rsl/>",
    ] {
        let html = format!(
            r#"<!doctype html><html><head><link rel="license" type="application/rsl+xml" href="{non_http}"></head><body></body></html>"#
        );
        let signals = readers.markup_use_signals(UseSignals::default(), &html, &page_url, &work);
        assert!(
            prefs
                .document_judged(
                    page_url.as_str(),
                    &signals,
                    None,
                    |location: Url| async move {
                        assert_eq!(
                            location.path(),
                            "/.well-known/tdmrep.json",
                            "non-HTTP RSL URL must never be fetched: {location}"
                        );
                        Answer::Response {
                            status: 404,
                            body: Vec::new(),
                        }
                    },
                )
                .await
                .is_ok()
        );
    }

    // Userinfo and `#fragment` variants must strip credentials before calling `fetch`
    // and share a single normalized RSL cache entry.
    let fetched_rsl = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rsl_body = br#"<?xml version="1.0" encoding="UTF-8"?><rsl xmlns="https://rslstandard.org/rsl"><content url="https://example.test/"><license><prohibits type="usage">ai-train</prohibits></license></content></rsl>"#.to_vec();
    for raw_license in [
        "https://alice:secret@example.test/license.xml?v=1#one",
        "https://bob:other@example.test/license.xml?v=1#two",
        "https://example.test/license.xml?v=1",
    ] {
        let headers: Headers = [(
            "link",
            format!(r#"<{raw_license}>; rel="license"; type="application/rsl+xml""#),
        )]
        .into_iter()
        .collect();
        let signals = readers.markup_use_signals(
            UseSignals::of(&headers),
            "<!doctype html><html><head></head><body></body></html>",
            &page_url,
            &work,
        );
        let err = prefs
            .document_judged(page_url.as_str(), &signals, None, {
                let urls = Arc::clone(&fetched_rsl);
                let body = rsl_body.clone();
                move |location: Url| {
                    let urls = Arc::clone(&urls);
                    let body = body.clone();
                    async move {
                        if location.path() == "/.well-known/tdmrep.json" {
                            return Answer::Response {
                                status: 404,
                                body: Vec::new(),
                            };
                        }
                        urls.lock().unwrap().push(location.to_string());
                        Answer::Response { status: 200, body }
                    }
                }
            })
            .await
            .unwrap_err();
        let super::NotAllowed::Refused(refusal) = err else {
            panic!("expected Refused, got {err:?}");
        };
        assert_eq!(refusal.by, super::RefusedBy::UseSignals);
    }
    assert_eq!(
        *fetched_rsl.lock().unwrap(),
        vec!["https://example.test/license.xml?v=1".to_owned()]
    );
}

#[test]
fn declared_purpose_is_always_retained_even_when_respect_use_signals_is_off_or_search() {
    use goodfetch_protocol::site_preferences::Purpose;

    let default_search = preferences_of(&json!({
        "respect_use_signals": false,
        "purpose": "search",
    }));
    assert_eq!(default_search.declared_purpose(), Purpose::Search);
    assert!(!default_search.honours_use_signals());

    let off_ai_train = preferences_of(&json!({
        "respect_use_signals": false,
        "purpose": "ai-train",
    }));
    assert_eq!(off_ai_train.declared_purpose(), Purpose::AiTrain);
    assert!(!off_ai_train.honours_use_signals());

    let on_ai_input = preferences_of(&json!({
        "respect_use_signals": true,
        "purpose": "ai-input",
    }));
    assert_eq!(on_ai_input.declared_purpose(), Purpose::AiInput);
    assert!(on_ai_input.honours_use_signals());

    let on_collect = preferences_of(&json!({
        "respect_use_signals": true,
        "purpose": "collect",
    }));
    assert_eq!(on_collect.declared_purpose(), Purpose::Collect);
    assert!(on_collect.honours_use_signals());
}
