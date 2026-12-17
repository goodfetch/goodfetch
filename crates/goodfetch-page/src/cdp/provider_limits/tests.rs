//! Cloud-browser provider limits tests (ADRs 0040, 0053, 0088; #743):
//! verifies provider key canonicalization without leaking secrets, ceiling
//! halving on HTTP 429 refusal, recovery after quiet periods, and cross-Run
//! waiting for a Permit through shared Politeness.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests run on the test Clock and Tokio's paused clock (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::politeness::{
    Ending, Holder, KeyState, PermitRule, Politeness, PolitenessOptions, SharedRule, Verdict,
};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use rstest::rstest;
use rusqlite::Connection;
use tokio_util::sync::CancellationToken;

use super::{
    PermitOutcome, ProviderRule, ProviderState, TABLES, TakenPermit, provider_key, take_outcome,
    taken,
};

const KEY: &str = "cdp_provider cloud.example:443";

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn file() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    connection
}

fn admit(file: &Connection, key: &str, in_flight: u64, now: SystemTime) -> Verdict {
    let state = ProviderState::load(file, key, ()).unwrap();
    ProviderRule::default().admit(&state, in_flight, now)
}

fn ended(file: &Connection, key: &str, in_flight: u64, ending: Ending, now: SystemTime) {
    let mut state = ProviderState::load(file, key, ()).unwrap();
    let _ = ProviderRule::default().ended(&mut state, in_flight, ending, now);
    state.save(file, key, &()).unwrap();
}

/// Provider keys collapse scheme (`http`/`ws` vs `https`/`wss`), case, and
/// path while separating distinct accounts by username or header Secret
/// reference — never including passwords, query strings, or Secret values.
///
/// Covers: story:5-71
#[test]
fn provider_key_normalizes_endpoint_and_strips_query_and_password() {
    let mut headers_a = BTreeMap::new();
    headers_a.insert("Authorization".to_owned(), "env:CLOUD_KEY_A".to_owned());
    let mut headers_b = BTreeMap::new();
    headers_b.insert("Authorization".to_owned(), "env:CLOUD_KEY_B".to_owned());

    let from_https = provider_key(
        "https://Connect.Cloud.Test/json/version?apiKey=secret123",
        &headers_a,
    )
    .unwrap();
    let from_wss = provider_key(
        "wss://connect.cloud.test:443/devtools/browser/abc?token=other",
        &headers_a,
    )
    .unwrap();
    let other_account = provider_key("wss://connect.cloud.test/connect", &headers_b).unwrap();
    let with_basic_auth = provider_key(
        "wss://customer-1:super-secret-pass@brd.cloud.test:9222/connect",
        &BTreeMap::new(),
    )
    .unwrap();

    assert_eq!(from_https, from_wss);
    assert_ne!(from_https, other_account);
    assert!(!from_https.contains("secret123"));
    assert!(!with_basic_auth.contains("super-secret-pass"));
    assert!(with_basic_auth.contains("customer-1"));
}

/// A provider's 429 refusal halves the learned ceiling from the count in
/// flight (min 1) so further opens wait, while an abandoned open does not
/// disturb the ceiling and successes at ceiling after `RECOVERY` grow it back.
///
/// Covers: `story:5-71`
#[rstest]
#[case::backoff(Ending::BackOff(None))]
#[case::until(Ending::Until(at(30_000)))]
fn refusal_halves_provider_ceiling_and_recovers_after_quiet_period(#[case] abandoned: Ending) {
    let file = file();

    // Unlearned provider admits freely.
    assert_eq!(admit(&file, KEY, 10, at(0)), Verdict::Go);

    // 1 held + 1 refused (2 tried) -> ceiling halves to 1.
    ended(&file, KEY, 1, Ending::TooManyRequests(None), at(0));
    assert_eq!(admit(&file, KEY, 0, at(0)), Verdict::Go);
    assert_eq!(admit(&file, KEY, 1, at(0)), Verdict::Busy);

    // Abandoned open (e.g. non-429 error) neither lowers nor raises ceiling.
    ended(&file, KEY, 0, abandoned, at(10_000));
    assert_eq!(admit(&file, KEY, 1, at(10_000)), Verdict::Busy);

    // Success at the ceiling after RECOVERY (10s) grows ceiling to 2.
    ended(&file, KEY, 0, Ending::Done, at(10_000));
    assert_eq!(admit(&file, KEY, 1, at(10_000)), Verdict::Go);
    assert_eq!(admit(&file, KEY, 2, at(10_000)), Verdict::Busy);
}

/// When Run 1 holds a Permit and a provider 429 halves the ceiling to 1, a
/// second Run sharing Politeness waits for room and wakes as soon as Run 1
/// releases its Permit.
///
/// Covers: story:5-71
#[tokio::test(start_paused = true)]
async fn second_run_waits_for_permit_until_first_run_releases() {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), &owner).unwrap();
    let clock = Clock::paused(at(0));
    let run1 = Holder {
        run_id: "run-1".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("run-1"),
        delegates: true,
    };
    let run2 = Holder {
        run_id: "run-2".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("run-2"),
        delegates: true,
    };
    let rule = SharedRule::new(ProviderRule::default());
    let reclaim_check = goodfetch_engine::waits::Waits::default().politeness_reclaim_check;
    let ending = CancellationToken::new();

    // Run 1 takes the first Permit.
    let TakenPermit::Granted(permit1) = taken(
        &politeness,
        KEY,
        &run1,
        &rule,
        &clock,
        &ending,
        reclaim_check,
    )
    .await
    else {
        panic!("run 1 gets first Permit");
    };
    // Run 2 tries a second Permit and hits provider 429 -> ceiling halves to 1.
    let TakenPermit::Granted(permit2_refused) = taken(
        &politeness,
        KEY,
        &run2,
        &rule,
        &clock,
        &ending,
        reclaim_check,
    )
    .await
    else {
        panic!("run 2 initially admitted before ceiling learned");
    };
    politeness
        .give_back(
            permit2_refused,
            rule.clone(),
            Ending::TooManyRequests(None),
            clock.wall(),
        )
        .await
        .unwrap();

    // Now Run 2 tries again: it must wait while Run 1 holds permit1, then wake
    // immediately once Run 1 gives permit1 back.
    let started = clock.now();
    let run2_wait = async {
        let permit = taken(
            &politeness,
            KEY,
            &run2,
            &rule,
            &clock,
            &ending,
            reclaim_check,
        )
        .await;
        (permit, clock.now())
    };
    let ((permit2, acquired_at), ()) = tokio::join!(run2_wait, async {
        clock.sleep(Duration::from_secs(2)).await;
        politeness
            .give_back(permit1, rule.clone(), Ending::Done, clock.wall())
            .await
            .unwrap();
    });

    assert!(
        matches!(permit2, TakenPermit::Granted(_)),
        "run 2 wakes once run 1 releases its Permit"
    );
    assert!(
        acquired_at >= started + Duration::from_secs(2),
        "run 2 must wait until run 1 releases after 2s (elapsed {:?})",
        acquired_at.saturating_duration_since(started)
    );
}

/// Cancelling a Run/Session while waiting for a Permit returns
/// `PermitOutcome::Cancelled`, never `PermitOutcome::Unlimited`.
///
/// Covers: story:5-71
#[tokio::test(start_paused = true)]
async fn cancelled_take_returns_cancelled_outcome() {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), &owner).unwrap();
    let clock = Clock::paused(at(0));
    let run1 = Holder {
        run_id: "run-1".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("run-1"),
        delegates: true,
    };
    let run2 = Holder {
        run_id: "run-2".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("run-2"),
        delegates: true,
    };
    let rule = SharedRule::new(ProviderRule::default());
    let reclaim_check = goodfetch_engine::waits::Waits::default().politeness_reclaim_check;
    let run1_ending = CancellationToken::new();
    let run2_ending = CancellationToken::new();

    let TakenPermit::Granted(_permit1) = taken(
        &politeness,
        KEY,
        &run1,
        &rule,
        &clock,
        &run1_ending,
        reclaim_check,
    )
    .await
    else {
        panic!("run 1 gets first Permit");
    };
    let TakenPermit::Granted(permit2_refused) = taken(
        &politeness,
        KEY,
        &run2,
        &rule,
        &clock,
        &run2_ending,
        reclaim_check,
    )
    .await
    else {
        panic!("run 2 initially admitted before ceiling learned");
    };
    politeness
        .give_back(
            permit2_refused,
            rule.clone(),
            Ending::TooManyRequests(None),
            clock.wall(),
        )
        .await
        .unwrap();

    let (outcome, ()) = tokio::join!(
        take_outcome(
            &politeness,
            KEY,
            &run2,
            &rule,
            &clock,
            &run2_ending,
            reclaim_check
        ),
        async {
            clock.sleep(Duration::from_millis(50)).await;
            run2_ending.cancel();
        }
    );

    assert!(
        matches!(outcome, PermitOutcome::Cancelled),
        "cancelled wait must return PermitOutcome::Cancelled, never Unlimited"
    );
}

/// Cloud-browser `cdp_url` provider limits retain contracted degradation to
/// `PermitOutcome::Unlimited` when Politeness fails locally, contrasting with
/// mandatory proxy Permits that fail closed unsent (#4904).
///
/// Covers: story:5-71
#[tokio::test(start_paused = true)]
async fn provider_limit_failure_still_degrades_to_unlimited_when_not_cancelled() {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), &owner).unwrap();
    owner.stop().await;

    let clock = Clock::paused(at(0));
    let holder = Holder {
        run_id: "run-degraded".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("run-degraded"),
        delegates: true,
    };
    let rule = SharedRule::new(ProviderRule::default());
    let reclaim_check = goodfetch_engine::waits::Waits::default().politeness_reclaim_check;
    let ending = CancellationToken::new();

    let outcome = take_outcome(
        &politeness,
        KEY,
        &holder,
        &rule,
        &clock,
        &ending,
        reclaim_check,
    )
    .await;

    assert!(
        matches!(outcome, PermitOutcome::Unlimited),
        "cloud-browser provider limits keep allowed degradation on local Politeness failure"
    );
}
