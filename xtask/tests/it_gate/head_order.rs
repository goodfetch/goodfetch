//! The incremental gate reruns Vitest, Playwright and pytest in the head's
//! order (ADR 0135, the owner's F8, option B): a part runs `just test
//! <suite> --shuffled-all <crates>`, the repository's own recipe, whose
//! shuffling runners take no member filter and the seed `ci/order-seed.sh`
//! gives the tree under test. These tests run that recipe in a fixture,
//! with stand-ins for cargo and pnpm and the repository's installed pytest.
//! The local gate is repository tooling, so the module declares no Feature.
#![cfg(unix)]

use crate::common::head_order_fixture::fixture;

/// `--shuffled-all` runs Vitest, Playwright and pytest with no member
/// filter and the head's seed, as over the whole workspace, and narrows
/// nextest alone to the crates given.
#[test]
fn shuffled_all_runs_the_shuffling_runners_unfiltered_in_the_heads_order() {
    let fixture = fixture();
    fixture.workspace.commit_all();
    let seed = fixture.seed();

    let run = fixture.test(&["pre-merge", "--shuffled-all", "a-crate", "other"]);

    let ran = |prefix: &str| -> Vec<&String> {
        run.calls
            .iter()
            .filter(|call| call.starts_with(prefix))
            .collect()
    };
    assert!(
        ran("cargo insta test -p a-crate ").len() == 1,
        "{:?}\n{}",
        run.calls,
        run.output
    );
    let vitest_seed = seed.parse::<u64>().unwrap() % (1_u64 << 53);
    assert_eq!(
        ran("pnpm exec vitest run"),
        [&format!(
            "pnpm exec vitest run --sequence.shuffle.tests --sequence.shuffle.files --sequence.seed={vitest_seed}"
        )]
    );
    assert_eq!(
        ran("pnpm exec playwright test"),
        [&format!(
            "pnpm exec playwright test --pass-with-no-tests --shuffle={seed}"
        )]
    );
    let pytest_calls = ran("uv run pytest");
    assert_eq!(pytest_calls.len(), 1, "{pytest_calls:?}");
    let pytest_argv: Vec<&str> = pytest_calls[0].split_whitespace().collect();
    assert_eq!(
        pytest_argv.get(..4),
        Some(["uv", "run", "pytest", "-n"].as_slice()),
        "{pytest_calls:?}"
    );
    assert!(
        pytest_argv
            .get(4)
            .is_some_and(|w| w.parse::<usize>().is_ok() || *w == "auto"),
        "expected xdist worker count in {pytest_calls:?}"
    );
    let seed_arg = format!("--randomly-seed={seed}");
    assert_eq!(
        pytest_argv.get(5..),
        Some(["--dist=loadgroup", "-p", "randomly", seed_arg.as_str()].as_slice()),
        "{pytest_calls:?}"
    );
}

/// A test that passes in one tree's order and fails in another's fails the
/// head-order rerun on the second tree, while the part without it (the
/// gate before option B, which reused `ordered`) passes there.
#[test]
fn an_order_dependent_test_fails_the_head_order_rerun_of_a_reused_member() {
    let fixture = fixture();
    let mut passed_in_its_order = false;
    let mut failed_in_its_order = false;
    // Pin xdist to 1 worker (`-n 1 --dist=loadgroup`) so iterating up to 40
    // trees does not spawn 16-32 worker processes per iteration under load.
    let pytest_env = [("GOODFETCH_PYTEST_WORKERS", "1")];
    for n in 0..40 {
        fixture
            .workspace
            .write("tree.txt", format!("{n}\n").as_bytes());
        fixture.workspace.commit_all();

        let rerun = fixture.test_with_env(&["pre-merge", "--shuffled-all", "other"], &pytest_env);

        if rerun.code == Some(0) {
            passed_in_its_order = true;
        } else {
            assert!(
                rerun.output.contains("test_second ran before test_first"),
                "{}",
                rerun.output
            );
            let without = fixture.test_with_env(&["pre-merge", "other"], &pytest_env);
            assert_eq!(without.code, Some(0), "{}", without.output);
            failed_in_its_order = true;
        }
        if passed_in_its_order && failed_in_its_order {
            return;
        }
    }
    panic!(
        "40 trees gave no pair of orders: passed {passed_in_its_order}, failed {failed_in_its_order}"
    );
}
