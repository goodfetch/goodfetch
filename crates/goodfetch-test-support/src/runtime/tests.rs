use std::time::Duration;

use proptest::test_runner::RngSeed;
use rstest::rstest;

use crate::variables::{
    PROPTEST_CASES_VARIABLE, PROPTEST_ROTATING_VARIABLE, SEED_VARIABLE, SUITE_VARIABLE, Suite,
    Variables,
};

use super::{
    ProptestConfigError, T3_MIN_PROPTEST_CASES, proptest_config_for, proptest_config_from, runtime,
};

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
fn t3_rotating_proptest_enforces_at_least_256_cases_distinct_per_test_seeds_and_rejects_malformed_cases()
 {
    let fixed_vars = Variables::from_iter([
        (SUITE_VARIABLE, "quick"),
        (SEED_VARIABLE, "9"),
        (PROPTEST_CASES_VARIABLE, "512"),
    ]);
    let fixed_quick = proptest_config_from(&fixed_vars, "mod::test_a").unwrap();
    assert_eq!(fixed_quick.cases, 16);
    assert_eq!(fixed_quick.rng_seed, RngSeed::Fixed(9));

    let t3_default_vars = Variables::from_iter([
        (SUITE_VARIABLE, "quick"),
        (PROPTEST_ROTATING_VARIABLE, "1"),
        (SEED_VARIABLE, "987654"),
    ]);
    let t3_a = proptest_config_from(&t3_default_vars, "mod::test_a").unwrap();
    let t3_b = proptest_config_from(&t3_default_vars, "mod::test_b").unwrap();
    assert_eq!(t3_a.cases, T3_MIN_PROPTEST_CASES);
    assert_eq!(t3_b.cases, T3_MIN_PROPTEST_CASES);
    assert_ne!(
        t3_a.rng_seed, t3_b.rng_seed,
        "distinct tests must not share one raw rotating seed"
    );

    let t3_clamped_vars = Variables::from_iter([
        (SUITE_VARIABLE, "quick"),
        (PROPTEST_ROTATING_VARIABLE, "1"),
        (SEED_VARIABLE, "987654"),
        (PROPTEST_CASES_VARIABLE, "64"),
    ]);
    let t3_clamped = proptest_config_from(&t3_clamped_vars, "mod::test_a").unwrap();
    assert_eq!(t3_clamped.cases, T3_MIN_PROPTEST_CASES);

    let t3_extended_vars = Variables::from_iter([
        (SUITE_VARIABLE, "pre-merge"),
        (PROPTEST_ROTATING_VARIABLE, "1"),
        (SEED_VARIABLE, "123456"),
        (PROPTEST_CASES_VARIABLE, "512"),
    ]);
    let t3_extended = proptest_config_from(&t3_extended_vars, "mod::test_a").unwrap();
    assert_eq!(t3_extended.cases, 512);

    let bad_cases_vars = Variables::from_iter([
        (PROPTEST_ROTATING_VARIABLE, "1"),
        (PROPTEST_CASES_VARIABLE, "not-a-number"),
    ]);
    assert!(matches!(
        proptest_config_from(&bad_cases_vars, "mod::test_a"),
        Err(ProptestConfigError::Cases(_))
    ));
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
