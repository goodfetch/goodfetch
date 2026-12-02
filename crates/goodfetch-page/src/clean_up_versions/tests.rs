#![expect(
    clippy::disallowed_methods,
    reason = "the tests read and write a temporary folder outside any engine, on the test Clock (ADR 0059)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "the unit tests bind a loopback TcpListener and count loads with an atomic"
)]

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_clean_up_rules::rules::{FilterLists, ListTexts};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_engine::pinned_download::Fetching;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::clean_up_rules::{
    CleanUpRulesManifest, MANIFEST_FILE, RulesLists, RulesSource,
};
use goodfetch_protocol::formats::CLEAN_UP_RULES;
use goodfetch_test_support::TestEnv;
use serde_json::json;

mod ahead;

use super::upstream::Fetches;
use super::{
    KEPT_VERSIONS, Kept, Sources, Unobtained, Version, Versions, manifest_file, now_of, replace,
};

/// Covers: story:5-97
#[test]
fn the_sources_state_is_replaced_whole_through_a_partial_file_that_does_not_stay() {
    let env = goodfetch_test_support::TestEnv::new();
    let state = env.folder().join("0.0").join("clean-up-rules.json");

    replace(&state, b"{\"upstream\":1}").unwrap();
    replace(&state, b"{\"upstream\":2}").unwrap();

    let mut left: Vec<String> = std::fs::read_dir(state.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(
        (std::fs::read_to_string(&state).unwrap(), left),
        (
            "{\"upstream\":2}".to_owned(),
            vec!["clean-up-rules.json".to_owned()]
        )
    );
}

/// A version is stale from 14 days after its date on, whatever the
/// calendar says when the test runs: the rule takes "now" (TESTING.md ›
/// Time), so the embedded part's date only moves where it goes stale.
/// Covers: story:5-97
#[rstest::rstest]
#[case::a_day_before_its_date(
    |published| published - jiff::SignedDuration::from_hours(24),
    false
)]
#[case::on_its_date(|published| published, false)]
#[case::a_second_before_fourteen_days_after(
    |published| published + jiff::SignedDuration::from_secs(14 * 24 * 3600 - 1),
    false
)]
#[case::fourteen_days_after(
    |published| published + jiff::SignedDuration::from_hours(14 * 24),
    true
)]
#[case::at_the_end_of_time(|_| jiff::Timestamp::MAX, true)]
fn a_version_goes_stale_14_days_after_its_date_on_any_calendar(
    #[case] now: fn(jiff::Timestamp) -> jiff::Timestamp,
    #[case] stale: bool,
) {
    let embedded = Version::embedded();
    let published = jiff::Timestamp::try_from(embedded.manifest.published_at).unwrap();

    let judged = embedded.stale(now(published));

    assert_eq!(judged, stale);
}

/// The test Clock's start.
fn clock() -> Clock {
    Clock::paused(UNIX_EPOCH + Duration::from_hours(491_001))
}

/// The sources of `env`'s home whose Filter lists are all at `origin`.
fn sources(env: &TestEnv, clock: Clock, origin: &str) -> Sources {
    let home = Home::new(env.home().to_path_buf());
    let lists: BTreeMap<String, String> = ["ads", "trackers", "annoyances", "unbreak"]
        .into_iter()
        .map(|list| (list.to_owned(), format!("https://{origin}/{list}.txt")))
        .collect();
    Sources {
        fetching: Fetching::new(clock),
        kept: Kept::in_home(
            &home,
            TaskOwner::root(BlockingPolicy::Inline),
            goodfetch_engine::browser_cache::VerifyMode::Changed,
        ),
        state: env.folder().join("clean-up-rules.json"),
        channel: String::new(),
        lists,
        limits: Limits::default(),
    }
}

/// A version of the lists `sources` names, fetched before `now` and
/// expired since, kept and named by their state as the last one fetched.
async fn expired_version(sources: &Sources, now: jiff::Timestamp) -> Version {
    let manifest = CleanUpRulesManifest {
        format_version: CLEAN_UP_RULES.version,
        source: RulesSource::Upstream,
        published_at: SystemTime::from(now - jiff::SignedDuration::from_hours(48)),
        expires_at: Some(SystemTime::from(now - jiff::SignedDuration::from_hours(24))),
        lists: RulesLists {
            ads: "easylist.txt".to_owned(),
            trackers: "easyprivacy.txt".to_owned(),
            annoyances: "fanboy-annoyance.txt".to_owned(),
            unbreak: "brave-unbreak.txt".to_owned(),
        },
    };
    let mut files: Vec<(String, Vec<u8>)> = manifest
        .lists
        .files()
        .into_iter()
        .map(|(_, file)| (file.to_owned(), b"||ads.example^\n".to_vec()))
        .collect();
    files.push((MANIFEST_FILE.to_owned(), manifest_file(&manifest)));
    let (version, _) = sources
        .kept
        .keep(RulesSource::Upstream, files, now)
        .await
        .unwrap();
    sources
        .write_state(json!({ "upstream": { "version": version.digest, "lists": sources.lists } }))
        .await;
    version
}

/// When the re-fetch of an expired version stalls past
/// `clean_up.fetch_timeout`, a new Run holds to the last version fetched,
/// as it does when the re-fetch is refused, never to the embedded part:
/// the timeout bounds the fetch, not the reading of what the machine has.
/// Covers: story:5-97
#[tokio::test(start_paused = true)]
async fn a_refetch_that_stalls_past_the_timeout_keeps_the_last_version_fetched() {
    let env = TestEnv::new();
    // Connections queue on it and are never answered.
    let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
    let clock = clock();
    let now = now_of(clock);
    let sources = sources(&env, clock, &stalled.local_addr().unwrap().to_string());
    let last = expired_version(&sources, now).await;

    let newest = Fetches::default()
        .newest(&sources, now, clock, Duration::from_secs(2))
        .await;

    assert_eq!(
        newest
            .map(|version| version.digest)
            .map_err(|failure| failure.to_string()),
        Ok(last.digest)
    );
}

/// Runs that start together with no version fetched share one fetch of
/// the lists, and its outcome: here one connection to a source that hangs
/// up, and the same failure for both.
#[tokio::test]
async fn runs_starting_together_share_one_fetch_of_the_lists() {
    let env = TestEnv::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = listener.local_addr().unwrap().to_string();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let clock = clock();
    let now = now_of(clock);
    let (first, second) = (sources(&env, clock, &origin), sources(&env, clock, &origin));
    let fetches = Fetches::default();
    let limit = Duration::from_secs(30);

    let both = tokio::join!(
        fetches.newest(&first, now, clock, limit),
        fetches.newest(&second, now, clock, limit),
    );

    let reason = |newest: Result<Version, Unobtained>| newest.map(|_| ()).map_err(|f| f.reason());
    assert_eq!(
        (
            connections.load(Ordering::SeqCst),
            reason(both.0),
            reason(both.1)
        ),
        (1, Err("unreachable"), Err("unreachable"))
    );
}

/// A version whose files no longer read, which several of a Run's first
/// pages ask for at once, is loaded once, and every one of them gets its
/// failure; a page asking later tries again.
#[tokio::test(start_paused = true)]
async fn concurrent_loads_of_a_version_that_does_not_read_fail_together() {
    let versions = Versions::new(|_| false);
    let clock = clock();
    let loads = AtomicUsize::new(0);
    let load = || async {
        loads.fetch_add(1, Ordering::SeqCst);
        clock.sleep(Duration::from_secs(1)).await;
        Err::<goodfetch_clean_up_rules::rules::FilterLists, _>(Unobtained::NotLoaded(
            "it is gone".to_owned(),
        ))
    };
    let digest = format!("sha256:{}", "0".repeat(64));

    let (first, second) = tokio::join!(
        versions.loaded_once(&digest, load),
        versions.loaded_once(&digest, load),
    );
    let together = loads.load(Ordering::SeqCst);
    let later = versions.loaded_once(&digest, load).await;

    let reason = |loaded: Result<Arc<_>, Unobtained>| loaded.map(|_| ()).map_err(|f| f.reason());
    assert_eq!(
        (
            together,
            reason(first),
            reason(second),
            loads.load(Ordering::SeqCst),
            reason(later)
        ),
        (
            1,
            Err("not_loaded"),
            Err("not_loaded"),
            2,
            Err("not_loaded")
        )
    );
}

/// Compiles no rule, counting each load on `loads`.
fn empty_lists(loads: &AtomicUsize) -> FilterLists {
    loads.fetch_add(1, Ordering::SeqCst);
    FilterLists::compile(&ListTexts {
        ads: "",
        trackers: "",
        annoyances: "",
        unbreak: "",
    })
}

/// A digest of its own for each of `n`.
fn digest_of(n: usize) -> String {
    format!("sha256:{n:064}")
}

/// A version whose Runs all ended is not loaded again for the next Run
/// that holds to it: the engine keeps it, within its bound.
#[tokio::test]
async fn the_next_run_on_a_version_no_run_holds_reuses_its_lists() {
    let versions = Versions::new(|_| false);
    let loads = AtomicUsize::new(0);
    let load = || std::future::ready(Ok::<_, Unobtained>(empty_lists(&loads)));

    let first = versions.loaded_once(&digest_of(1), load).await.unwrap();
    drop(first);
    let next = versions.loaded_once(&digest_of(1), load).await;

    assert_eq!((next.is_ok(), loads.load(Ordering::SeqCst)), (true, 1));
}

/// The engine keeps at most `KEPT_VERSIONS` versions no Run holds, the
/// most recently used: an older one is loaded again.
#[tokio::test]
async fn versions_no_run_holds_are_kept_within_their_bound() {
    let versions = Versions::new(|_| false);
    let loads = AtomicUsize::new(0);
    let load = || std::future::ready(Ok::<_, Unobtained>(empty_lists(&loads)));

    for n in 0..=KEPT_VERSIONS {
        drop(versions.loaded_once(&digest_of(n), load).await.unwrap());
    }
    let newest = versions.loaded_once(&digest_of(KEPT_VERSIONS), load).await;
    let after_newest = loads.load(Ordering::SeqCst);
    let oldest = versions.loaded_once(&digest_of(0), load).await;

    assert_eq!(
        (
            newest.is_ok(),
            after_newest,
            oldest.is_ok(),
            loads.load(Ordering::SeqCst)
        ),
        (true, KEPT_VERSIONS + 1, true, KEPT_VERSIONS + 2)
    );
}

/// Switching Clean-up rules versions via `Versions::refresh_run` invokes
/// `Interception`'s `on_switch` callback (`HostCaches::clear_run` and served
/// cosmetic cache eviction), dropping the Run's `filter_lists.host_cache`
/// entries and reading the new version's generic set so no page mixes versions,
/// while throttling repeated refresh checks within `REFRESH_CHECK_INTERVAL`
/// (spec #2164 story 11, #1873).
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test exercises Interception, Versions::refresh_run, HostCaches::clear_run, served cosmetic eviction, and refresh throttling"
)]
#[tokio::test(start_paused = true)]
async fn switching_clean_up_rules_drops_host_cache_and_uses_new_generic_set() {
    use goodfetch_clean_up_rules::removal::{self, Rules};
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::RunStateLocation;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::runs::{EndedBy, Start, Started};
    use goodfetch_engine::settings::Opening;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::{RunId, RunKind, Tags};
    use goodfetch_protocol::settings::UPSTREAM_LISTS;
    use serde_json::{Map, Value};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use crate::interception::{Interception, RunPowers};

    const SWITCH_TEST_OP: Operation = Operation {
        name: "test.switch_clean_up",
        description: "Exercises Versions::refresh_run -> on_switch -> HostCaches::clear_run.",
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

    async fn keep_fresh(sources: &Sources, now: jiff::Timestamp, ads_rule: &str) -> Version {
        let manifest = CleanUpRulesManifest {
            format_version: CLEAN_UP_RULES.version,
            source: RulesSource::Upstream,
            published_at: SystemTime::from(now - jiff::SignedDuration::from_hours(1)),
            expires_at: Some(SystemTime::from(now + jiff::SignedDuration::from_hours(24))),
            lists: RulesLists {
                ads: "easylist.txt".to_owned(),
                trackers: "easyprivacy.txt".to_owned(),
                annoyances: "fanboy-annoyance.txt".to_owned(),
                unbreak: "brave-unbreak.txt".to_owned(),
            },
        };
        let mut files: Vec<(String, Vec<u8>)> = manifest
            .lists
            .files()
            .into_iter()
            .map(|(list, file)| {
                let body = if list == "ads" {
                    ads_rule.as_bytes().to_vec()
                } else {
                    Vec::new()
                };
                (file.to_owned(), body)
            })
            .collect();
        files.push((MANIFEST_FILE.to_owned(), manifest_file(&manifest)));
        let (version, _) = sources
            .kept
            .keep(RulesSource::Upstream, files, now)
            .await
            .unwrap();
        version
    }

    let env = TestEnv::new();
    let product_version = ProductVersion::parse("1.4.0").unwrap();
    let home = Home::new(env.home().to_owned());
    let state_path = home.per_major(&product_version).join(super::STATE_FILE);
    let upstream_lists: BTreeMap<String, String> = UPSTREAM_LISTS
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let test_clock = Clock::paused(env.start_time());
    let now = now_of(test_clock);

    let prep_sources = Sources {
        fetching: Fetching::new(test_clock),
        kept: Kept::in_home(
            &home,
            TaskOwner::root(BlockingPolicy::Inline),
            goodfetch_engine::browser_cache::VerifyMode::Changed,
        ),
        state: state_path.clone(),
        channel: String::new(),
        lists: upstream_lists.clone(),
        limits: Limits::default(),
    };
    let v1 = keep_fresh(&prep_sources, now, "##.v1-ad\n").await;
    let v2 = keep_fresh(&prep_sources, now, "##.v2-ad\n").await;
    assert_ne!(v1.digest, v2.digest);
    prep_sources
        .write_state(json!({
            "upstream": { "version": v1.digest, "lists": upstream_lists }
        }))
        .await;

    let interception = Interception::default();
    let interception_for_op = interception.clone();
    let state_for_op = state_path.clone();
    let lists_for_op = upstream_lists.clone();
    let v1_digest = v1.digest.clone();
    let v2_digest = v2.digest.clone();
    let clock_for_op = test_clock;

    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(
            Contribution::new("test")
                .with_clean_up_versions(interception.versions() as _)
                .with_handler(Handler::new(
                    &SWITCH_TEST_OP,
                    move |_params: Value, context: CallContext| {
                        let interception = interception_for_op.clone();
                        let state_path = state_for_op.clone();
                        let upstream_lists = lists_for_op.clone();
                        let v1_digest = v1_digest.clone();
                        let v2_digest = v2_digest.clone();
                        async move {
                            let settings_map: Map<String, Value> = serde_json::from_value(json!({
                                "clean_up": { "update": "upstream", "follow_latest": true },
                                "filter_lists": { "ads": true }
                            }))
                            .unwrap();
                            let (settings, _) = context
                                .engine()
                                .settings()
                                .open(Opening {
                                    run: Some(Product::Collie),
                                    settings: settings_map,
                                    ..Opening::default()
                                })
                                .await
                                .unwrap();
                            let started = context
                                .runs()
                                .start(Start {
                                    run_id: Some(RunId::parse("switch-cache").unwrap()),
                                    tags: Tags::default(),
                                    kind: RunKind::Collie,
                                    needs: Product::Collie,
                                    inputs: BTreeMap::new(),
                                    ended_by: EndedBy::Driver,
                                    initialize: None,
                                    policy_version: None,
                                    weakened: Vec::new(),
                                    binding: None,
                                    clean_up_digest: None,
                                    checkpoint_interval: None,
                                    timeout: None,
                                    settings: Some(settings),
                                    detached: false,
                                })
                                .await
                                .map_err(goodfetch_engine::run::start_error)?;
                            let Started::New(run) = started else {
                                panic!("expected new Run");
                            };
                            let powers = RunPowers::new(
                                run.identity.clone(),
                                run.state.clone(),
                                run.trace.clone(),
                                run.warnings.clone(),
                                run.keys.secrets().clone(),
                                run.governor.clone(),
                            );
                            let refresher = context
                                .runs()
                                .clean_up_refresher(&run, RunKind::Collie)
                                .expect("clean_up_refresher");

                            let html = "<html><body><div class=\"v1-ad\">old</div><div class=\"v2-ad\">new</div><p>keep</p></body></html>";
                            let work = CountedWork::default();

                            // Page 1 under v1 populates the Run's HostCaches entry and removes only .v1-ad.
                            let cosmetic1 = interception
                                .served_cosmetic(&powers)
                                .await
                                .expect("cosmetic v1");
                            assert_eq!(cosmetic1.version, v1_digest);
                            let doc1 = work.parse_html(Row::PageParses, html);
                            let removed1 = removal::remove(
                                &doc1,
                                "https://news.test/story",
                                Rules {
                                    lists: &cosmetic1.lists,
                                    version: &cosmetic1.version,
                                    choices: &cosmetic1.choices,
                                    hosts: &cosmetic1.hosts,
                                },
                                &work,
                            );
                            assert_eq!(
                                removed1
                                    .removed
                                    .iter()
                                    .map(|r| r.rule.as_str())
                                    .collect::<Vec<_>>(),
                                vec![".v1-ad"]
                            );
                            assert_eq!(
                                cosmetic1.hosts.entries(),
                                1,
                                "v1 must populate the Run's host cache"
                            );

                            // Publish v2 into the upstream state file and trigger Versions::refresh_run.
                            replace(
                                &state_path,
                                json!({
                                    "upstream": { "version": v2_digest, "lists": upstream_lists }
                                })
                                .to_string()
                                .as_bytes(),
                            )
                            .unwrap();
                            let switched = refresher
                                .refresh()
                                .await
                                .expect("refresh_run must switch from v1 to v2");
                            assert_eq!(switched.from_version, v1_digest);
                            assert_eq!(switched.to_version, v2_digest);

                            // The switch callback itself (Versions::refresh_run -> on_switch -> HostCaches::clear_run)
                            // must have cleared the Run's host cache without any manual hosts.clear().
                            assert_eq!(
                                cosmetic1.hosts.entries(),
                                0,
                                "on_switch must clear HostCaches for the Run"
                            );

                            // Page 2 fetches refreshed served_cosmetic (evicted by on_switch) on v2
                            // sharing the same cleared HostCache and removes only .v2-ad.
                            let cosmetic2 = interception
                                .served_cosmetic(&powers)
                                .await
                                .expect("cosmetic v2");
                            assert_eq!(cosmetic2.version, v2_digest);
                            assert!(
                                Arc::ptr_eq(&cosmetic1.hosts, &cosmetic2.hosts),
                                "Run keeps the same cleared HostCache instance"
                            );
                            let doc2 = work.parse_html(Row::PageParses, html);
                            let removed2 = removal::remove(
                                &doc2,
                                "https://news.test/story",
                                Rules {
                                    lists: &cosmetic2.lists,
                                    version: &cosmetic2.version,
                                    choices: &cosmetic2.choices,
                                    hosts: &cosmetic2.hosts,
                                },
                                &work,
                            );
                            assert_eq!(
                                removed2
                                    .removed
                                    .iter()
                                    .map(|r| r.rule.as_str())
                                    .collect::<Vec<_>>(),
                                vec![".v2-ad"]
                            );
                            assert_eq!(cosmetic2.hosts.entries(), 1);

                            // Immediately calling refresh() again within REFRESH_CHECK_INTERVAL is
                            // throttled (no disk check), even if state changes on disk.
                            replace(
                                &state_path,
                                json!({
                                    "upstream": { "version": v1_digest, "lists": upstream_lists }
                                })
                                .to_string()
                                .as_bytes(),
                            )
                            .unwrap();
                            assert!(
                                refresher.refresh().await.is_none(),
                                "refresh_run must throttle immediate re-checks"
                            );
                            // Advancing past REFRESH_CHECK_INTERVAL allows the next check to proceed.
                            clock_for_op.sleep(Duration::from_secs(61)).await;
                            let switched_back = refresher
                                .refresh()
                                .await
                                .expect("refresh_run must check again after throttle interval");
                            assert_eq!(switched_back.to_version, v1_digest);
                            assert_eq!(cosmetic2.hosts.entries(), 0);

                            drop(run);
                            Ok::<_, CallError>(json!({ "ok": true }))
                        }
                    },
                )),
        );
    let engine = Engine::new(
        Identity {
            product: Product::Collie,
            product_version,
            channel: Channel::CratesIo,
        },
        &composition,
    )
    .unwrap();
    let deps = Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home,
        clock: test_clock,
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
        let hello = reply(
            0,
            "hello",
            json!({
                "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION,
                "surface": "rust",
                "needs": "collie",
                "product_version": "1.4.0",
            }),
        )
        .await;
        assert!(hello["error"].is_null(), "{hello}");
        let res = reply(1, "test.switch_clean_up", json!({})).await;
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["result"], json!({ "ok": true }));
        drop(reply);
        writer.shutdown().await.unwrap();
    };
    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), deps),
        client
    );
    served.unwrap();
}
