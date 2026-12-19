//! The order every suite runs its tests in (ADR 0064; TESTING.md,
//! Randomness): the order seed is the first 8 bytes of the tree under test,
//! read as an unsigned integer, which `ci/order-seed.sh` prints, and
//! `ci/order-arguments.sh` turns it into each runner's arguments. This
//! spec's stories stay outside the Feature inventory (#325, Out of Scope),
//! so the module declares no Feature.

use std::path::{Path, PathBuf};

use rstest::rstest;

use crate::common::workspace::{Workspace, node_bin, venv_bin};

/// The tree with no entry, whose hash every Git repository knows.
const EMPTY_TREE_SEED: &str = "5441014405922516665";

/// The empty tree's hash starts with `4b825dc642cb6eb9`, 5441014405922516665
/// as an unsigned integer.
#[test]
fn order_seed_is_the_first_eight_bytes_of_the_head_tree() {
    let workspace = Workspace::from_fixture("empty");
    workspace.remove("README.md");
    workspace.commit_all();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/order-seed.sh");

    let output = workspace
        .command("bash")
        .arg(script)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        EMPTY_TREE_SEED
    );
}

/// The repository's `ci/order-arguments.sh`, which the justfile's recipes
/// pass each runner.
fn order_arguments(workspace: &Workspace, runner: &str, seed: &str) -> Vec<String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/order-arguments.sh");
    let output = workspace
        .command("bash")
        .arg(script)
        .arg(runner)
        .env("GOODFETCH_ORDER_SEED", seed)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Eight tests of `runner`, one per file, so a runner that orders files
/// orders them; each appends its number to `order.log` as it runs, since a
/// JUnit file lists tests by file, not in the order they ran.
fn write_eight_tests(workspace: &Workspace, runner: &str) {
    for n in 1..=8 {
        match runner {
            "vitest" => workspace.write(
                &format!("web/order{n}.test.ts"),
                format!(
                    "import {{ appendFileSync }} from \"node:fs\";\nimport {{ test }} from \"vitest\";\ntest(\"order {n}\", () => appendFileSync(\"order.log\", \"{n}\\n\"));\n"
                )
                .as_bytes(),
            ),
            "playwright" => workspace.write(
                &format!("e2e/order{n}.spec.ts"),
                format!(
                    "import {{ appendFileSync }} from \"node:fs\";\nimport {{ test }} from \"@playwright/test\";\ntest(\"order {n}\", () => appendFileSync(\"order.log\", \"{n}\\n\"));\n"
                )
                .as_bytes(),
            ),
            "pytest" => workspace.write(
                &format!("tests/test_order{n}.py"),
                format!(
                    "from pathlib import Path\n\n\ndef test_order_{n}() -> None:\n    with Path(\"order.log\").open(\"a\") as log:\n        log.write(\"{n}\\n\")\n"
                )
                .as_bytes(),
            ),
            _ => panic!("no runner {runner}"),
        }
    }
}

/// The order `runner` ran the fixture's eight tests in, under `seed`.
fn order(workspace: &Workspace, runner: &str, seed: &str) -> Vec<String> {
    let arguments = order_arguments(workspace, runner, seed);
    let (program, base): (PathBuf, Vec<&str>) = match runner {
        "vitest" => (node_bin("vitest"), vec!["run", "--no-file-parallelism"]),
        "playwright" => (node_bin("playwright"), vec!["test", "--workers=1"]),
        "pytest" => (venv_bin("pytest"), vec!["-p", "no:cacheprovider", "tests"]),
        _ => panic!("no runner {runner}"),
    };
    // A run before this one wrote its own order.
    let _ = std::fs::remove_file(workspace.path().join("order.log"));
    let output = workspace
        .command(workspace.path().join(program))
        .args(base)
        .args(&arguments)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    workspace
        .read_text("order.log")
        .lines()
        .map(str::to_owned)
        .collect()
}

/// One seed gives one order in each runner, and another seed another
/// (ADR 0064; #333): the arguments the justfile passes seed each runner's
/// order, so a failure's order repeats with its tree.
#[rstest]
#[case::vitest("vitest")]
#[case::playwright("playwright")]
#[case::pytest("pytest")]
fn one_seed_gives_one_order_in_each_runner_and_another_seed_another(#[case] runner: &str) {
    let workspace = Workspace::from_fixture("quarantine");
    workspace.link_installed_runners();
    write_eight_tests(&workspace, runner);

    let first = order(&workspace, runner, "17");
    let again = order(&workspace, runner, "17");
    let other = order(&workspace, runner, "4242");

    assert_eq!(first.len(), 8, "{first:?}");
    assert_eq!(first, again);
    assert_ne!(first, other);
}

/// Vitest order-seed reduction (`E4`, #4323): any 64-bit unsigned seed above
/// `2^53` is reduced modulo `2^53` in `ci/order-arguments.sh vitest` (matching
/// `vitest.config.ts`), while Playwright and pytest keep the raw 64-bit seed.
#[rstest]
#[case::empty_tree(EMPTY_TREE_SEED)]
#[case::just_above_2_pow_53("9007199254740993")]
#[case::observed_64bit_high_bit_1("12345678901234567890")]
#[case::observed_64bit_u64_max("18446744073709551615")]
fn vitest_order_argument_reduces_64bit_seeds_modulo_2_pow_53_without_changing_other_runners(
    #[case] seed_text: &str,
) {
    const TWO_POW_53: u64 = 1u64 << 53;
    let seed: u64 = seed_text.parse().unwrap();
    let expected_vitest = seed % TWO_POW_53;
    assert!(expected_vitest < TWO_POW_53);

    let workspace = Workspace::from_fixture("empty");
    let vitest = order_arguments(&workspace, "vitest", seed_text);
    assert_eq!(
        vitest,
        vec![
            "--sequence.shuffle.tests",
            "--sequence.shuffle.files",
            &format!("--sequence.seed={expected_vitest}"),
        ]
    );
    assert_eq!(
        order_arguments(&workspace, "playwright", seed_text),
        vec![format!("--shuffle={seed_text}")]
    );
    assert_eq!(
        order_arguments(&workspace, "pytest", seed_text),
        vec![
            "-p".to_owned(),
            "randomly".to_owned(),
            format!("--randomly-seed={seed_text}"),
        ]
    );
}

/// Two consecutive 64-bit seeds above `2^63` (`12345678901234567890` and
/// `12345678901234567891`, IEEE-754 ULP = 2048) collapse to the exact same
/// IEEE-754 double if passed unreduced, but after modulo-2^53 reduction Vitest
/// produces distinct, deterministic shuffle orders.
#[test]
fn vitest_shuffle_with_large_64bit_seeds_produces_distinct_reproducible_orders() {
    let workspace = Workspace::from_fixture("quarantine");
    workspace.link_installed_runners();
    write_eight_tests(&workspace, "vitest");

    let seed_a = "12345678901234567890";
    let seed_b = "12345678901234567891";

    let first_a = order(&workspace, "vitest", seed_a);
    let again_a = order(&workspace, "vitest", seed_a);
    let first_b = order(&workspace, "vitest", seed_b);

    assert_eq!(first_a.len(), 8, "{first_a:?}");
    assert_eq!(first_a, again_a);
    assert_ne!(
        first_a, first_b,
        "large 64-bit seeds must not collapse in Vitest shuffle"
    );
}
