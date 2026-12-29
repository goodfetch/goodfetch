//! The fixture-size check: no fixture file exceeds 256 KiB and every
//! `*.source.toml` provenance file parses as valid TOML (ADR 0062).
//! Covers: story:1-107

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

/// TESTING.md's limit, 256 KiB.
const LIMIT: usize = 262_144;

#[rstest]
#[case::beside_a_crates_tests("crates/goodfetch-engine/tests/it/fixtures/page.html")]
#[case::in_shared_test_support("test-support/fixtures/corpus/page.html")]
// ci/proofs/ holds the static checks' fixtures, though no folder there is
// named `fixtures`.
#[case::of_a_static_checks_proof("ci/proofs/insta/missing/src/lib.rs")]
fn fixture_over_256_kib_fails(#[case] path: &str) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(path, &vec![b'x'; LIMIT + 1]);

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(outcome.findings(), vec![finding("oversized-fixture", path)]);
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::fixture_of_exactly_256_kib("test-support/fixtures/page.html", LIMIT)]
#[case::large_file_outside_a_fixtures_folder("crates/goodfetch-engine/src/table.bin", LIMIT * 2)]
#[case::frozen_research("rnd/lab/fixtures/page.html", LIMIT * 2)]
#[case::vitest_reference_screenshot(
    "test-support/fixtures/pages/__screenshots__/page.visual.test.ts/page-chromium.png",
    LIMIT * 2
)]
#[case::playwright_reference_screenshot(
    "test-support/fixtures/pages/page.visual.spec.ts-snapshots/page-visual.png",
    LIMIT * 2
)]
fn file_within_the_rule_passes(#[case] path: &str, #[case] size: usize) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(path, &vec![b'x'; size]);

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::inside_fixtures(
    "proving-ground/fixtures/codecs/bad.source.toml",
    "command = \"\"\"b\"\\0\"\"\"\"\n"
)]
#[case::outside_fixtures(
    "crates/goodfetch-engine/iana/bad.source.toml",
    "generator = \"iana\"\ncommand = \"\"\"b\"\\a\"\"\"\"\n"
)]
#[case::unclosed_array_outside_fixtures(
    "crates/foxhound/goodfetch-foxhound/benches/bad.source.toml",
    "version = [1, 2\n"
)]
fn invalid_source_toml_fails(#[case] path: &str, #[case] contents: &str) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(path, contents.as_bytes());

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("invalid-source-toml", path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(
        outcome.stdout.lines().count(),
        1,
        "invalid `.source.toml` finding must be single-line:\n{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

#[test]
fn invalid_source_toml_stays_single_line_and_bounded_for_long_lines() {
    let workspace = Workspace::from_fixture("empty");
    let path = "proving-ground/fixtures/codecs/long.source.toml";
    let padding = "x".repeat(4096);
    workspace.write(path, format!("command = \"{padding}\\a\"\n").as_bytes());

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("invalid-source-toml", path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(
        outcome.stdout.lines().count(),
        1,
        "finding must stay single-line:\n{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.len() < 512,
        "finding must not dump the offending line ({} bytes):\n{}",
        outcome.stdout.len(),
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

#[cfg(unix)]
#[test]
fn source_toml_symlinks_are_skipped_without_io_error() {
    let workspace = Workspace::from_fixture("empty");
    let demo = workspace.path().join("crates/demo");
    std::fs::create_dir_all(demo.join("target_dir")).unwrap();
    std::os::unix::fs::symlink(demo.join("missing.toml"), demo.join("dangling.source.toml"))
        .unwrap();
    std::os::unix::fs::symlink(demo.join("target_dir"), demo.join("dir.source.toml")).unwrap();

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[test]
fn non_utf8_source_toml_fails() {
    let workspace = Workspace::from_fixture("empty");
    let path = "proving-ground/fixtures/codecs/binary.source.toml";
    workspace.write(path, &[0xff, 0xfe, 0x00]);

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("invalid-source-toml", path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

#[rstest]
#[case::valid_inside_fixtures(
    "proving-ground/fixtures/codecs/good.source.toml",
    "generator = \"libxaac\"\ncommand = '''b\"\\0\" + b\"\\x02\"'''\n"
)]
#[case::valid_outside_fixtures(
    "crates/goodfetch-engine/iana/good.source.toml",
    "generator = \"iana\"\nversion = \"2026-01-01\"\ncommand = '''curl -sSL https://example.invalid'''\n"
)]
#[case::malformed_in_frozen_research(
    "rnd/lab/fixtures/bad.source.toml",
    "command = \"\"\"b\"\\0\"\"\"\"\n"
)]
#[case::malformed_in_static_checks_proofs(
    "ci/proofs/bad.source.toml",
    "command = \"\"\"b\"\\0\"\"\"\"\n"
)]
fn valid_or_excluded_source_toml_passes(#[case] path: &str, #[case] contents: &str) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(path, contents.as_bytes());

    let outcome = workspace.xtask(&["fixture-size"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}
