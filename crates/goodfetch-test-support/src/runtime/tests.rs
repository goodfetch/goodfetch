use std::time::Duration;

use proptest::test_runner::RngSeed;
use rstest::rstest;

use crate::variables::Suite;

use super::{T3_MIN_PROPTEST_CASES, proptest_config_for, proptest_config_for_mode, runtime};

#[rstest]
#[case::quick(Suite::Quick, 16)]
#[case::pre_merge(Suite::PreMerge, 256)]
#[case::release(Suite::Release, 256)]
fn proptest_config_takes_the_suites_case_count(#[case] suite: Suite, #[case] cases: u32) {
    let config = proptest_config_for(suite, 9);

    assert_eq!(config.cases, cases);
}

#[test]
fn proptest_config_runs_on_the_tests_seed() {
    let config = proptest_config_for(Suite::Quick, 9);

    assert_eq!(config.rng_seed, RngSeed::Fixed(9));
}

#[test]
fn t3_rotating_proptest_enforces_at_least_256_cases_while_t1_t2_stay_fixed() {
    let fixed_quick = proptest_config_for_mode(Suite::Quick, 9, false, Some(512));
    assert_eq!(fixed_quick.cases, 16);
    assert_eq!(fixed_quick.rng_seed, RngSeed::Fixed(9));

    let t3_default = proptest_config_for_mode(Suite::Quick, 987_654, true, None);
    assert_eq!(t3_default.cases, T3_MIN_PROPTEST_CASES);
    assert_eq!(t3_default.rng_seed, RngSeed::Fixed(987_654));

    let t3_clamped = proptest_config_for_mode(Suite::Quick, 987_654, true, Some(64));
    assert_eq!(t3_clamped.cases, T3_MIN_PROPTEST_CASES);

    let t3_extended = proptest_config_for_mode(Suite::PreMerge, 123_456, true, Some(512));
    assert_eq!(t3_extended.cases, 512);
    assert_eq!(t3_extended.rng_seed, RngSeed::Fixed(123_456));
}

#[test]
fn runtime_runs_on_a_paused_clock() {
    let runtime = runtime();

    #[expect(
        clippy::disallowed_methods,
        reason = "reads the paused clock the runtime advances"
    )]
    let waited = runtime.block_on(async {
        let start = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(3600)).await;
        start.elapsed()
    });

    assert_eq!(waited, Duration::from_secs(3600));
}
