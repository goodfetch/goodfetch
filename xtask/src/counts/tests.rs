//! `ROWS` and `NOT_RUN_YET` against the counters of
//! `goodfetch_counted_work::Row`, so the command's rows and the counted work
//! cannot drift apart.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use super::{
    B1, B4, BuildProfile, CALLGRIND_NAMES_VARIABLE, FAMILIES, NOT_RUN_YET, ROWS, UnderValgrind,
    build_command, is_counter_infra_path, median_u64,
};

/// The rows whose figure a benchmark reads outside Counted work: Callgrind's
/// call counts of SQLite's prepare and of `CountedWork`'s constructor, its
/// instructions beneath the clean-up's removal, beneath a selector's
/// compilation and beneath the generic set's build, a counting VFS's syncs,
/// E6's sums over its off cell and over its cell of a Run's own Politeness,
/// its transactions in the cell at `politeness.delegation: false` and in
/// the cell of two engines crawling one site,
/// the evidence rows' sum over the cell with learning off, the page waits at
/// `full`, which `F2.page_waits`' counter counts in the cells at that level,
/// and the lease reads past the memory budget, which `F3.lease_reads`'
/// counter counts in the cell at budget 0.
const READ_ELSEWHERE: [&str; 23] = [
    "E2.log_prepares",
    "E2.prepares",
    "E3.prepares",
    "E6.off_work",
    "E6.private_transactions",
    "E6.shared_transactions",
    "E6.undelegated_transactions",
    "F1.clean_up_instructions",
    "F1.generic_set_instructions",
    "F1.selector_compilation_instructions",
    "F1.selector_compilations.startup",
    "F2.configuration_reads.engine",
    "F2.learning_off_evidence",
    "F2.page_waits.full",
    "F2.prepares",
    "F2.syncs",
    "F2.syncs.run",
    "F2.transactions.run",
    "F3.counted_work_constructions",
    "F3.lease_reads.spilled",
    "F3.prepares",
    "F3.prepares.hop",
    "F3.prepares.sitemap",
];

/// Every counter is a row of the command, counted or not run yet, and each
/// counted row with no counter is read under Valgrind or elsewhere.
#[test]
fn the_commands_rows_are_the_counters_and_the_figures_read_elsewhere() {
    let counters: BTreeSet<&str> = goodfetch_counted_work::Row::ALL
        .iter()
        .map(|row| row.name())
        .collect();
    let rows: BTreeSet<&str> = ROWS.iter().map(|row| row.name).collect();
    let not_run_yet: BTreeSet<&str> = NOT_RUN_YET.iter().map(|row| row.name).collect();
    let valgrind: BTreeSet<&str> = ROWS
        .iter()
        .filter(|row| row.valgrind.is_some())
        .map(|row| row.name)
        .collect();

    assert_eq!(
        rows.intersection(&not_run_yet).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "rows both counted and not run yet"
    );
    let listed: BTreeSet<&str> = rows.union(&not_run_yet).copied().collect();
    assert_eq!(
        counters.difference(&listed).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "counters no row of `xtask counts` holds"
    );
    let read_elsewhere: BTreeSet<&str> = valgrind.union(&READ_ELSEWHERE.into()).copied().collect();
    assert_eq!(
        rows.difference(&counters).copied().collect::<BTreeSet<_>>(),
        read_elsewhere,
        "counted rows with no counter, against those read under Valgrind or elsewhere"
    );
}

/// Under Valgrind a family's cells come from its example or from its
/// benchmark, never both, so no row of the other goes unread.
#[test]
fn a_family_reads_its_rows_under_valgrind_from_one_place() {
    let families = |example: bool| -> BTreeSet<&str> {
        ROWS.iter()
            .filter(|row| match row.valgrind {
                Some(UnderValgrind::Example) => example,
                Some(UnderValgrind::Benchmark(_)) => !example,
                None => false,
            })
            .map(|row| row.family)
            .collect()
    };
    let both: Vec<_> = families(true)
        .intersection(&families(false))
        .copied()
        .collect();
    assert!(both.is_empty(), "families read from both: {both:?}");
}

/// The benchmarks' build of an example sets the variable on which the
/// cfg's two readers set `goodfetch_callgrind_names` on themselves, in the
/// folder it is given, and gives no flag to every crate, so its dependencies'
/// compiler calls are those of the benchmarks' own build; the dev build sets
/// nothing.
#[test]
fn the_optimized_build_gives_the_callgrind_names_to_its_readers_alone() {
    let folder = Path::new("target/goodfetch_callgrind_names");
    let sets_variable = |profile: BuildProfile, dir: Option<&Path>| {
        build_command(&B1, profile, dir, OsStr::new("cargo"))
            .get_envs()
            .any(|(name, value)| name == CALLGRIND_NAMES_VARIABLE && value.is_some())
    };
    let optimized = build_command(
        &B1,
        BuildProfile::BenchCallgrindNames,
        Some(folder),
        OsStr::new("cargo"),
    );
    let arguments: Vec<&OsStr> = optimized.get_args().collect();

    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == [OsStr::new("--profile"), OsStr::new("bench")]),
        "the optimized build is the benchmarks' profile: {arguments:?}"
    );
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == [OsStr::new("--target-dir"), folder.as_os_str()]),
        "the optimized build is in the folder it is given: {arguments:?}"
    );
    assert!(
        !arguments.iter().any(|argument| {
            *argument == "--config" || argument.to_string_lossy().contains("rustflags")
        }),
        "no flags of its own for every crate: {arguments:?}"
    );
    assert!(
        sets_variable(BuildProfile::BenchCallgrindNames, Some(folder)),
        "the optimized build sets the variable"
    );
    assert!(
        !sets_variable(BuildProfile::Dev, None),
        "the dev build does not"
    );
    assert!(
        !sets_variable(BuildProfile::Bench, None),
        "the unified bench build does not set CALLGRIND_NAMES_VARIABLE"
    );
}

#[test]
fn b4_deep_build_uses_unified_bench_profile() {
    let cmd = build_command(&B4, BuildProfile::Bench, None, OsStr::new("cargo"));
    let args: Vec<&OsStr> = cmd.get_args().collect();
    assert!(
        args.windows(2)
            .any(|pair| pair == [OsStr::new("--profile"), OsStr::new("bench")]),
        "B4 must compile with --profile bench: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == [OsStr::new("--example"), OsStr::new("counts-extraction")]),
        "B4 must build counts-extraction: {args:?}"
    );
    assert!(
        !cmd.get_envs()
            .any(|(name, value)| name == CALLGRIND_NAMES_VARIABLE && value.is_some()),
        "B4 bench build must not set GOODFETCH_CALLGRIND_NAMES"
    );
}

#[test]
fn median_u64_selects_middle_of_three_and_ignores_outliers() {
    assert_eq!(median_u64(&[]), None);
    assert_eq!(median_u64(&[42]), Some(42));
    assert_eq!(median_u64(&[100, 999_999, 102]), Some(102));
    assert_eq!(median_u64(&[10, 20, 30, 40]), Some(25));
}

#[test]
fn counter_infra_path_matches_only_counter_infrastructure() {
    assert!(is_counter_infra_path(
        "crates/goodfetch-counted-work/src/lib.rs"
    ));
    assert!(is_counter_infra_path(
        "crates/goodfetch-test-support/src/callgrind.rs"
    ));
    assert!(is_counter_infra_path(
        "crates/goodfetch-test-support/src/counting_vfs.rs"
    ));
    assert!(is_counter_infra_path(
        "crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs"
    ));
    assert!(is_counter_infra_path(
        "crates/goodfetch-engine/examples/counts.rs"
    ));
    assert!(is_counter_infra_path(
        "crates/goodfetch-engine/examples/support/charge_counts.rs"
    ));
    assert!(is_counter_infra_path("xtask/src/counts.rs"));
    assert!(!is_counter_infra_path(
        "crates/goodfetch-engine/src/audit.rs"
    ));
    assert!(!is_counter_infra_path("README.md"));
}

/// Each family's harness, the example Cargo builds for its target, is one of
/// the gate's own files by the workspace's Floor, so a family cannot be added
/// outside that list (issue 2606).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test of the workspace's own register; the blocking-fs ban targets async crates (STYLE.md)"
)]
fn every_family_harness_is_one_of_the_gates_own_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let testing = std::fs::read_to_string(root.join(crate::register::TESTING_FILE)).unwrap();
    let register = crate::floor_guard::register::read_testing_sections(&testing)
        .unwrap()
        .unwrap();
    let packages = crate::metadata::packages(OsStr::new("cargo"), &root).unwrap();

    let unlisted: Vec<String> = FAMILIES
        .iter()
        .map(|family| {
            let package = packages
                .iter()
                .find(|package| package.name == family.package)
                .unwrap();
            let harness = package
                .targets
                .iter()
                .find(|target| {
                    target.name == family.target && target.kind.iter().any(|kind| kind == "example")
                })
                .unwrap();
            harness
                .src_path
                .canonicalize()
                .unwrap()
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|harness| !register.is_gate_file(harness))
        .collect();

    assert_eq!(unlisted, Vec::<String>::new());
}
