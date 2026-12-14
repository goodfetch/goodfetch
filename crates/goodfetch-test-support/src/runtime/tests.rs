use std::str::FromStr as _;
use std::time::Duration;

use proptest::test_runner::{Config, PersistedSeed, RngSeed};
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

#[rstest]
#[case::t2_pre_merge(&[(SUITE_VARIABLE, "pre-merge")])]
#[case::quick_suite(&[(SUITE_VARIABLE, "quick")])]
#[case::t3_rotating(&[(SUITE_VARIABLE, "pre-merge"), (PROPTEST_ROTATING_VARIABLE, "1")])]
fn suite_runs_replay_committed_proptest_regressions_without_writing_files(
    #[case] pairs: &[(&str, &str)],
) {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("src");
    let reg_dir = dir.path().join("proptest-regressions");
    let src_file = src_dir.join("sample.rs");
    let reg_file = reg_dir.join("sample.txt");
    let committed_line = "cc 0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20\n";
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test fixture filesystem setup"
    )]
    {
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&reg_dir).unwrap();
        std::fs::write(src_dir.join("lib.rs"), "").unwrap();
        std::fs::write(&src_file, "").unwrap();
        std::fs::write(&reg_file, committed_line).unwrap();
    }

    let src_static: &'static str =
        Box::leak(src_file.to_str().unwrap().to_owned().into_boxed_str());
    let variables = Variables::from_iter(pairs.iter().copied());
    let mut persistence = proptest_config_from(&variables, "sample::prop")
        .unwrap()
        .failure_persistence
        .expect("suite runs keep failure_persistence enabled for replay");

    let loaded = persistence.load_persisted_failures2(Some(src_static));
    let expected_seed =
        PersistedSeed::from_str(committed_line.trim()).expect("valid persisted seed");
    assert_eq!(loaded, vec![expected_seed]);

    let new_seed = PersistedSeed::from_str(
        "cc fffefdfcfbfaf9f8f7f6f5f4f3f2f1f0efeeedecebeae9e8e7e6e5e4e3e2e1e0",
    )
    .expect("valid persisted seed");
    persistence.save_persisted_failure2(Some(src_static), new_seed, &"boom");

    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test reads fixture file to assert no writes occurred"
    )]
    let after = std::fs::read_to_string(&reg_file).unwrap();
    assert_eq!(
        after, committed_line,
        "suite run must not dirty proptest-regressions on failure"
    );
}

#[test]
fn direct_run_without_suite_variable_keeps_default_proptest_persistence() {
    let config = proptest_config_from(&Variables::default(), "sample::prop").unwrap();
    assert_eq!(
        config.failure_persistence,
        Config::default().failure_persistence
    );
}

#[test]
fn held_clock_prevents_auto_advance_and_advances_explicitly() {
    let rt = runtime();
    #[expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "reads Tokio's paused clock and uses loopback socket to prove HeldClock prevents auto-advance"
    )]
    rt.block_on(async {
        let start = tokio::time::Instant::now();
        let mut hold = super::HeldClock::acquire();
        let mut timer = std::pin::pin!(tokio::time::sleep(Duration::from_secs(5)));
        // Poll once to register the timer on Tokio's paused timer wheel; without
        // HeldClock, waiting on real loopback I/O below would auto-advance the
        // paused clock to this deadline.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            std::future::Future::poll(timer.as_mut(), &mut cx).is_pending(),
            "registered timer must start pending before any clock advance"
        );
        // Real loopback I/O under HeldClock must not auto-advance paused timers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, server) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        client.unwrap();
        server.unwrap();
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "HeldClock must keep paused clock at zero during real socket I/O"
        );
        assert!(
            std::future::Future::poll(timer.as_mut(), &mut cx).is_pending(),
            "registered timer must remain pending until HeldClock::advance is called"
        );

        hold.advance(Duration::from_secs(5)).await;
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        assert!(
            std::future::Future::poll(timer.as_mut(), &mut cx).is_ready(),
            "registered timer must fire once HeldClock::advance reaches its deadline"
        );
        hold.finish().await;

        let ran = super::HeldClock::run(async { 42_u32 }).await;
        assert_eq!(ran, 42);
    });
}
