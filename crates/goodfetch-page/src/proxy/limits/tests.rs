//! A proxy's limits through the engine's rule interface (spec #213's Seam
//! 4, as the per-domain rule is tested), two runs' rules under their own
//! settings on one Politeness file's table, at wall readings the tests
//! give: each run's own cap against the count in flight together, the
//! interval since any sharing run's last start, the ceiling a proxy's own
//! refusal halves for every run, and its growing back after a quiet
//! period, which a site's answer never touches; and a wait for room on an
//! in-memory Politeness file, on Tokio's paused clock, ending with its Run.
#![expect(
    clippy::disallowed_methods,
    reason = "a wait's test runs on the test Clock and Tokio's paused clock (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::politeness::{
    Ending, Hold, Holder, Politeness, PolitenessOptions, SharedRule, Verdict,
};
use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Account, ProxyLimits, ProxyLimitsOpenError, ProxyRule, TABLES, TakenPermit, taken};

/// A rule's steps on a Politeness file's connection, each loading the
/// key's state and saving it as a Permit's take and give-back do.
mod on_file {
    use std::time::SystemTime;

    use goodfetch_engine::politeness::{Ending, KeyState, PermitRule, Verdict};
    use rusqlite::Connection;

    use super::ProxyRule;
    use crate::proxy::limits::Limits;

    pub(super) trait OnFile {
        fn admit(
            &self,
            file: &Connection,
            key: &str,
            in_flight: u64,
            now: SystemTime,
        ) -> rusqlite::Result<Verdict>;

        fn started(&self, file: &Connection, key: &str, now: SystemTime) -> rusqlite::Result<()>;

        fn ended(
            &self,
            file: &Connection,
            key: &str,
            in_flight: u64,
            ending: Ending,
            now: SystemTime,
        ) -> rusqlite::Result<Option<SystemTime>>;
    }

    impl OnFile for ProxyRule {
        fn admit(
            &self,
            file: &Connection,
            key: &str,
            in_flight: u64,
            now: SystemTime,
        ) -> rusqlite::Result<Verdict> {
            let limits = Limits::load(file, key, ())?;
            Ok(PermitRule::admit(self, &limits, in_flight, now))
        }

        fn started(&self, file: &Connection, key: &str, now: SystemTime) -> rusqlite::Result<()> {
            let mut limits = Limits::load(file, key, ())?;
            PermitRule::started(self, &mut limits, now);
            limits.save(file, key, &())
        }

        fn ended(
            &self,
            file: &Connection,
            key: &str,
            in_flight: u64,
            ending: Ending,
            now: SystemTime,
        ) -> rusqlite::Result<Option<SystemTime>> {
            let mut limits = Limits::load(file, key, ())?;
            let (retry_at, ()) = PermitRule::ended(self, &mut limits, in_flight, ending, now);
            limits.save(file, key, &())?;
            Ok(retry_at)
        }
    }
}

use on_file::OnFile as _;

const KEY: &str = "proxy http://127.0.0.1:3128 ";

fn file() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    connection
}

fn rule_of(run: Value) -> Result<ProxyRule, String> {
    let Value::Object(run) = run else {
        panic!("settings are a table");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &run, Product::Collie).unwrap(),
        ..Layers::default()
    };
    ProxyRule::of(&resolve(&layers, Product::Collie, Product::Collie).unwrap())
}

fn rule(run: Value) -> ProxyRule {
    rule_of(run).unwrap()
}

fn concurrency(cap: u64) -> ProxyRule {
    rule(json!({ "politeness": { "proxy": { "concurrency": cap } } }))
}

fn rate(per_second: u64) -> ProxyRule {
    rule(json!({ "politeness": { "proxy": { "rate": per_second } } }))
}

fn unlimited() -> ProxyRule {
    rule(json!({}))
}

fn at(milliseconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(491_001) + Duration::from_millis(milliseconds)
}

/// Covers: `story:5-90`, `setting:politeness.proxy.concurrency`
#[test]
fn a_stricter_run_waits_while_a_looser_one_goes_up_to_its_own_cap_through_one_proxy() {
    let file = file();

    let verdicts = (
        concurrency(1).admit(&file, KEY, 1, at(0)).unwrap(),
        concurrency(2).admit(&file, KEY, 1, at(0)).unwrap(),
        concurrency(2).admit(&file, KEY, 2, at(0)).unwrap(),
        unlimited().admit(&file, KEY, 50, at(0)).unwrap(),
    );

    assert_eq!(
        verdicts,
        (Verdict::Busy, Verdict::Go, Verdict::Busy, Verdict::Go)
    );
}

/// A concurrency of 0 would admit no request through the proxy, so every
/// navigation through it would wait forever: it is refused, and 1 is the
/// least it takes.
///
/// Covers: `story:5-90`, `setting:politeness.proxy.concurrency`
#[test]
fn a_proxy_concurrency_of_0_is_refused() {
    assert_eq!(
        (
            rule_of(json!({ "politeness": { "proxy": { "concurrency": 0 } } })).is_err(),
            rule_of(json!({ "politeness": { "proxy": { "concurrency": 1 } } })).is_ok(),
        ),
        (true, true)
    );
}

/// Covers: `story:5-90`, `setting:politeness.proxy.rate`
#[test]
fn a_run_starts_through_a_proxy_only_once_its_interval_passed_since_any_runs_last_start() {
    let file = file();
    unlimited().started(&file, KEY, at(1_000)).unwrap();

    let verdicts = (
        rate(2).admit(&file, KEY, 0, at(1_200)).unwrap(),
        rate(2).admit(&file, KEY, 0, at(1_500)).unwrap(),
        rate(1).admit(&file, KEY, 0, at(1_500)).unwrap(),
    );

    assert_eq!(
        verdicts,
        (
            Verdict::Until(at(1_500), Hold::Delay),
            Verdict::Go,
            Verdict::Until(at(2_000), Hold::Delay),
        )
    );
}

/// Covers: `story:5-90`
#[rstest]
#[case::from_the_count_in_flight(&[3], 2)]
#[case::from_the_ceiling_it_left(&[3, 1], 1)]
#[case::never_below_one(&[0, 0, 0], 1)]
fn a_refusal_by_the_proxy_itself_halves_its_ceiling_for_every_run(
    #[case] others_in_flight: &[u64],
    #[case] ceiling: u64,
) {
    let file = file();

    for others in others_in_flight {
        unlimited()
            .ended(&file, KEY, *others, Ending::TooManyRequests(None), at(0))
            .unwrap();
    }

    assert_eq!(
        (
            unlimited().admit(&file, KEY, ceiling - 1, at(0)).unwrap(),
            concurrency(5).admit(&file, KEY, ceiling, at(0)).unwrap(),
        ),
        (Verdict::Go, Verdict::Busy)
    );
}

/// Covers: `story:5-90`
#[test]
fn a_ceiling_grows_back_by_one_with_each_success_after_a_quiet_period() {
    let file = file();
    unlimited()
        .ended(&file, KEY, 1, Ending::TooManyRequests(None), at(0))
        .unwrap();

    unlimited()
        .ended(&file, KEY, 0, Ending::Done, at(5_000))
        .unwrap();
    let early = unlimited().admit(&file, KEY, 1, at(5_000)).unwrap();
    unlimited()
        .ended(&file, KEY, 0, Ending::Done, at(10_000))
        .unwrap();
    let grown = (
        unlimited().admit(&file, KEY, 1, at(10_000)).unwrap(),
        unlimited().admit(&file, KEY, 2, at(10_000)).unwrap(),
    );

    assert_eq!(
        (early, grown),
        (Verdict::Busy, (Verdict::Go, Verdict::Busy))
    );
}

/// A response that asks its site's key to wait still came through the proxy,
/// so it raises the proxy's ceiling as any other that ended well.
///
/// Covers: `story:5-90`
#[rstest]
#[case::backoff(Ending::BackOff(None))]
#[case::until(Ending::Until(at(30_000)))]
fn a_site_wait_still_counts_toward_proxy_recovery(#[case] ending: Ending) {
    let file = file();
    let rule = unlimited();
    rule.ended(&file, KEY, 1, Ending::TooManyRequests(None), at(0))
        .unwrap();

    rule.ended(&file, KEY, 0, ending, at(10_000)).unwrap();

    assert_eq!(rule.admit(&file, KEY, 1, at(10_000)).unwrap(), Verdict::Go);
    assert_eq!(
        rule.admit(&file, KEY, 2, at(10_000)).unwrap(),
        Verdict::Busy
    );
}

/// A ceiling grows back only while it binds: a request that ended well
/// with fewer in flight than the ceiling teaches nothing, so the ceiling
/// never grows past what was tried.
///
/// Covers: `story:5-90`
#[test]
fn a_ceiling_that_does_not_bind_grows_no_further() {
    let file = file();
    unlimited()
        .ended(&file, KEY, 7, Ending::TooManyRequests(None), at(0))
        .unwrap();

    for quiet in 1..=3 {
        unlimited()
            .ended(&file, KEY, 0, Ending::Done, at(quiet * 10_000))
            .unwrap();
    }

    assert_eq!(
        (
            unlimited().admit(&file, KEY, 3, at(30_000)).unwrap(),
            unlimited().admit(&file, KEY, 4, at(30_000)).unwrap(),
        ),
        (Verdict::Go, Verdict::Busy)
    );
}

/// A refusal halves the ceiling from what was in flight when it came, when
/// that is below the ceiling: the proxy refused that many, not the ceiling.
///
/// Covers: `story:5-90`
#[test]
fn a_refusal_halves_from_the_count_in_flight_when_it_is_below_the_ceiling() {
    let file = file();
    unlimited()
        .ended(&file, KEY, 15, Ending::TooManyRequests(None), at(0))
        .unwrap();

    unlimited()
        .ended(&file, KEY, 3, Ending::TooManyRequests(None), at(1_000))
        .unwrap();

    assert_eq!(
        (
            unlimited().admit(&file, KEY, 1, at(1_000)).unwrap(),
            unlimited().admit(&file, KEY, 2, at(1_000)).unwrap(),
        ),
        (Verdict::Go, Verdict::Busy)
    );
}

/// Covers: `story:5-90`
#[test]
fn a_request_that_ended_well_leaves_an_unlearned_proxy_without_a_ceiling() {
    let file = file();

    for others in [0, 4, 9] {
        unlimited()
            .ended(&file, KEY, others, Ending::Done, at(0))
            .unwrap();
    }

    assert_eq!(
        unlimited().admit(&file, KEY, 100, at(0)).unwrap(),
        Verdict::Go
    );
}

/// A Run's wait for room through a proxy every Permit of which another
/// request holds ends once the Run is cancelled, with no Permit, so its end
/// never waits for another Run's request.
///
/// Covers: `story:5-90`
#[tokio::test(start_paused = true)]
async fn a_wait_for_room_through_a_proxy_ends_once_its_run_is_cancelled() {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), &owner).unwrap();
    let clock = Clock::paused(at(0));
    let holder = Holder {
        run_id: "waiting".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("waiting"),
        delegates: true,
    };
    let rule = SharedRule::new(concurrency(1));
    let ending = CancellationToken::new();
    let reclaim_check = goodfetch_engine::waits::Waits::catalog_defaults().politeness_reclaim_check;
    let held = taken(
        &politeness,
        KEY,
        &holder,
        &rule,
        &clock,
        &ending,
        reclaim_check,
    )
    .await;

    let (waited, ()) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(600),
            taken(
                &politeness,
                KEY,
                &holder,
                &rule,
                &clock,
                &ending,
                reclaim_check,
            ),
        ),
        async {
            clock.sleep(Duration::from_secs(45)).await;
            ending.cancel();
        },
    );

    assert!(matches!(held, TakenPermit::Granted(_)));
    assert!(matches!(waited, Ok(TakenPermit::Cancelled)));
}

/// `taken` distinguishes a granted Permit, cancellation, an explicit refusal,
/// and a local Politeness store failure instead of collapsing failure into
/// `None` ("goes unlimited") (#4904).
#[tokio::test(start_paused = true)]
async fn taken_distinguishes_store_failure_refusal_and_cancellation() {
    struct AlwaysRefuse;
    impl goodfetch_engine::politeness::PermitRule for AlwaysRefuse {
        type State = super::Limits;
        fn reads(&self, _: goodfetch_engine::politeness::Step) {}
        fn admit(&self, _: &super::Limits, _: u64, now: SystemTime) -> Verdict {
            Verdict::Refused(now + Duration::from_secs(60))
        }
        fn started(&self, _: &mut super::Limits, _: SystemTime) {}
        fn ended(
            &self,
            _: &mut super::Limits,
            _: u64,
            _: Ending,
            _: SystemTime,
        ) -> (Option<SystemTime>, ()) {
            (None, ())
        }
    }

    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), &owner).unwrap();
    let clock = Clock::paused(at(0));
    let holder = Holder {
        run_id: "distinguish".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("distinguish"),
        delegates: true,
    };
    let ending = CancellationToken::new();
    let reclaim_check = goodfetch_engine::waits::Waits::catalog_defaults().politeness_reclaim_check;

    // 1. Explicit refusal is returned as `TakenPermit::Refused`, not `Cancelled` or `Granted`.
    let refused = taken(
        &politeness,
        KEY,
        &holder,
        &SharedRule::new(AlwaysRefuse),
        &clock,
        &ending,
        reclaim_check,
    )
    .await;
    assert!(matches!(refused, TakenPermit::Refused(_)));

    // 2. Stopping the Politeness actor causes `TakenPermit::Unavailable(Closed)` while
    //    `ending` is still uncancelled — never silent grant or cancellation.
    owner.stop().await;
    let unavailable = taken(
        &politeness,
        KEY,
        &holder,
        &SharedRule::new(concurrency(1)),
        &clock,
        &ending,
        reclaim_check,
    )
    .await;
    assert!(matches!(
        unavailable,
        TakenPermit::Unavailable(goodfetch_engine::politeness::PolitenessError::Closed)
    ));

    // 3. Pre-cancelled token returns `TakenPermit::Cancelled` without touching the store.
    ending.cancel();
    let cancelled = taken(
        &politeness,
        KEY,
        &holder,
        &SharedRule::new(concurrency(1)),
        &clock,
        &ending,
        reclaim_check,
    )
    .await;
    assert!(matches!(cancelled, TakenPermit::Cancelled));
}

/// Opening mandatory proxy limits when the Politeness file cannot open fails
/// with `ProxyLimitsOpenError::Politeness` (never silent `Ok(None)`), and
/// `SessionProxy` withholds proxied hops unsent with `run_state_unavailable`
/// while still allowing `proxy.bypass` direct routes; an unproxied Session
/// performs zero Politeness opens (#4904).
#[test]
fn store_open_failure_withholds_proxied_hops_while_bypass_and_unproxied_stay_clean() {
    use std::sync::Arc;

    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::politeness::{
        RunPoliteness, RunPolitenessParts, SharedPoliteness, SharedPolitenessParts,
    };
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::proxy::ProxyServer;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::{TestEnv, runtime};

    use crate::live_run::LiveRun;
    use crate::proxy::{Opening, RunPowers, SessionProxy};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;

        let run_case = async {
            // Point SharedPoliteness at a directory so SQLite open fails deterministically.
            let broken_path = env.home().join("not-a-politeness-file");
            std::fs::create_dir_all(&broken_path).unwrap();
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let session_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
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
                    Arc::clone(&store_owner),
                )),
                Arc::clone(&store_owner),
                live.run.identity.clock(),
            );
            let work = CountedWork::default();
            let options = PolitenessOptions {
                work: work.clone(),
                ..PolitenessOptions::default()
            };
            let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
                path: broken_path,
                options,
                tables: vec![TABLES],
                holder_gone: |_, _| false,
                engine: "test".to_owned(),
                clock: live.run.identity.clock(),
                secrets,
                owner: store_owner.part("Politeness store"),
            }));
            let broken_politeness = RunPoliteness::new(RunPolitenessParts {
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
                identity: live.run.identity.starting_on(&session_owner),
                secrets: live.run.keys.secrets().clone(),
                politeness: broken_politeness,
                charging: live.run.charging.clone(),
                refusals: live.run.engine.refusals(),
                plugins: Arc::clone(&live.run.plugins),
                trace: live.run.trace.clone(),
            };
            let opening = Opening {
                session: &SessionId("session-broken".to_owned()),
                ordinal: 1,
                currencies: &[],
                proxy_kind: None,
            };

            // 1. Disabled path: unproxied Session does zero Politeness work.
            let unproxied_settings =
                resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
            let unproxied = SessionProxy::open(&unproxied_settings, &powers, &opening)
                .await
                .unwrap();
            assert!(unproxied.is_none());
            assert_eq!(work.read(Row::PolitenessOpens), 0);
            assert_eq!(work.read(Row::PolitenessTransactions), 0);

            // 2. Direct ProxyLimits::open returns typed Politeness error, never silent None.
            let Value::Object(proxied_map) = json!({
                "proxy": { "server": "http://127.0.0.1:3128", "bypass": "direct.test" },
                "politeness": { "proxy": { "concurrency": 1 } },
            }) else {
                unreachable!()
            };
            let proxied_layers = Layers {
                run: Values::read(SettingsLayer::Run, &proxied_map, Product::Collie).unwrap(),
                ..Layers::default()
            };
            let proxied_settings =
                resolve(&proxied_layers, Product::Collie, Product::Collie).unwrap();
            let server = ProxyServer::parse("http://127.0.0.1:3128").unwrap();
            let open_err = ProxyLimits::open(
                &proxied_settings,
                &powers,
                Account::Proxy {
                    server: &server,
                    username: None,
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(open_err, ProxyLimitsOpenError::Politeness(_)));

            // 3. SessionProxy opens with OpenFailed: bypass route is still allowed,
            //    while every proxied hop fails closed with `run_state_unavailable` ("withheld unsent").
            let proxy = SessionProxy::open(&proxied_settings, &powers, &opening)
                .await
                .unwrap()
                .expect("proxied settings open a SessionProxy");
            assert!(proxy.bypasses("http://direct.test/ok"));
            assert!(!proxy.bypasses("http://proxied.test/start"));
            let withheld = proxy.permit().await.unwrap_err();
            assert_eq!(withheld.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(
                withheld.message().contains("withheld unsent"),
                "expected 'withheld unsent' in message: {}",
                withheld.message()
            );

            // 4. Cancellation takes precedence over cached OpenFailed, distinguishing
            //    Session close (`closed: "session"`) from Run stop.
            session_owner.cancel();
            let cancelled = proxy.permit().await.unwrap_err();
            assert_eq!(
                cancelled.code(),
                goodfetch_protocol::connection::CALL_CANCELLED.name
            );
            assert_eq!(
                cancelled.details().and_then(|d| d.get("closed")),
                Some(&json!("session")),
                "{cancelled:?}"
            );

            store_owner.stop().await;
            session_owner.stop().await;
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test finished"),
        }
        drop(live);
        engine.await;
    });
}
