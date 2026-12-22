//! `ROWS` and `NOT_RUN_YET` against the counters of
//! `goodfetch_counted_work::Row`, so the command's rows and the counted work
//! cannot drift apart.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

#[cfg(unix)]
use super::run_cancellable_stdout;
use super::{
    Arguments, B1, B2, B3, B4, BENCH_FEATURE_UNIFIER_PACKAGE, BuildProfile,
    CALLGRIND_NAMES_VARIABLE, FAMILIES, NOT_RUN_YET, PLANT_VARIABLE, ROWS, RunMode, UnderValgrind,
    build_bench_batch_command, build_command, is_counter_infra_path, median_u64,
    parallel_cargo_build_jobs, run_parallel_builds, select_rows, valgrind_bench_command,
    valgrind_bench_prebuild_command,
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
/// the lease reads past the memory budget, which `F3.lease_reads`'
/// counter counts in the cell at budget 0, B2's browser-observed CDP counters
/// (`C2.closed_root_commands` and `C5.body_reads`), and B1's `f6_sink`
/// loopback PostgreSQL wire round-trip counter (`F6.postgres_round_trips_per_batch`).
const READ_ELSEWHERE: [&str; 26] = [
    "C2.closed_root_commands",
    "C5.body_reads",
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
    "F6.postgres_round_trips_per_batch",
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

fn selected_packages(arguments: &[&OsStr]) -> Vec<String> {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == OsStr::new("-p") || pair[0] == OsStr::new("--package"))
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect()
}

/// Every `bench`-profile build in `xtask counts` (examples in `Bench` or
/// `BenchCallgrindNames`, plus B3's gungraun benches) selects the same
/// companion unifier package so Cargo resolver 3 unifies features identically
/// across all of them and `sccache` serves the second compile (#3411).
/// `Dev` builds do not add the unifier so they stay aligned with single-crate
/// `cargo test -p <crate>`.
#[test]
fn bench_profile_builds_unify_features_with_the_same_companion_package() {
    let folder = Path::new("target/goodfetch_callgrind_names");
    for (family, profile, dir) in [
        (&B1, BuildProfile::BenchCallgrindNames, Some(folder)),
        (&B1, BuildProfile::Bench, None),
        (&B2, BuildProfile::Bench, None),
        (&B3, BuildProfile::Bench, None),
        (&B4, BuildProfile::Bench, None),
    ] {
        let cmd = build_command(family, profile, dir, OsStr::new("cargo"));
        let args: Vec<&OsStr> = cmd.get_args().collect();
        let packages = selected_packages(&args);
        assert!(
            packages.iter().any(|pkg| pkg == family.package),
            "{} bench build must select its own package: {args:?}",
            family.name
        );
        assert!(
            packages
                .iter()
                .any(|pkg| pkg == BENCH_FEATURE_UNIFIER_PACKAGE),
            "{} bench build must select {BENCH_FEATURE_UNIFIER_PACKAGE}: {args:?}",
            family.name
        );
    }

    let dev_cmd = build_command(&B3, BuildProfile::Dev, None, OsStr::new("cargo"));
    let dev_args: Vec<&OsStr> = dev_cmd.get_args().collect();
    let dev_packages = selected_packages(&dev_args);
    assert_eq!(
        dev_packages,
        vec![B3.package.to_owned()],
        "dev build must select only the family's own package: {dev_args:?}"
    );

    let benchmark = B3
        .valgrind
        .as_ref()
        .expect("B3 declares its gungraun benchmark");
    let bench_cmd = valgrind_bench_command(
        &B3,
        benchmark,
        "instructions",
        Some("E1.instructions"),
        Path::new("/tmp/gungraun"),
        Path::new("/tmp/root"),
        OsStr::new("cargo"),
    );
    let bench_args: Vec<&OsStr> = bench_cmd.get_args().collect();
    let bench_packages = selected_packages(&bench_args);
    assert!(
        bench_packages.iter().any(|pkg| pkg == B3.package),
        "valgrind bench command must select B3's package: {bench_args:?}"
    );
    assert!(
        bench_packages
            .iter()
            .any(|pkg| pkg == BENCH_FEATURE_UNIFIER_PACKAGE),
        "valgrind bench command must select {BENCH_FEATURE_UNIFIER_PACKAGE}: {bench_args:?}"
    );
    assert!(
        bench_args
            .windows(2)
            .any(|pair| pair == [OsStr::new("--bench"), OsStr::new("instructions")]),
        "valgrind bench command must select the requested bench target: {bench_args:?}"
    );
    assert!(
        bench_cmd
            .get_envs()
            .any(|(name, value)| name == CALLGRIND_NAMES_VARIABLE && value.is_none()),
        "valgrind bench command must clear {CALLGRIND_NAMES_VARIABLE}"
    );
    assert!(
        bench_cmd
            .get_envs()
            .any(|(name, value)| name == PLANT_VARIABLE
                && value == Some(OsStr::new("E1.instructions"))),
        "valgrind bench command must pass {PLANT_VARIABLE} when planting"
    );
}

/// The companion unifier package must declare none of the example or bench
/// target names that `xtask counts` builds, so adding `-p <unifier>` unifies
/// Cargo features without compiling or running any extra target (#3411).
#[test]
fn bench_feature_unifier_declares_no_conflicting_counts_targets() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let packages = crate::metadata::packages(OsStr::new("cargo"), &root).unwrap();
    let unifier = packages
        .iter()
        .find(|pkg| pkg.name == BENCH_FEATURE_UNIFIER_PACKAGE)
        .unwrap_or_else(|| {
            panic!("workspace must contain {BENCH_FEATURE_UNIFIER_PACKAGE}");
        });

    let family_examples: BTreeSet<&str> = FAMILIES.iter().map(|family| family.target).collect();
    let valgrind_benches: BTreeSet<&str> = ROWS
        .iter()
        .filter_map(|row| match row.valgrind {
            Some(UnderValgrind::Benchmark(figure)) => Some(figure.target),
            Some(UnderValgrind::Example) | None => None,
        })
        .collect();

    let conflicting: Vec<(&str, &[String])> = unifier
        .targets
        .iter()
        .filter(|target| {
            (target.kind.iter().any(|kind| kind == "example")
                && family_examples.contains(target.name.as_str()))
                || (target.kind.iter().any(|kind| kind == "bench")
                    && valgrind_benches.contains(target.name.as_str()))
        })
        .map(|target| (target.name.as_str(), target.kind.as_slice()))
        .collect();

    assert!(
        conflicting.is_empty(),
        "{BENCH_FEATURE_UNIFIER_PACKAGE} must not declare targets matching counts examples or valgrind benches: {conflicting:?}"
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
    let protected_toml =
        std::fs::read_to_string(root.join(crate::floor_guard::register::PROTECTED_FILES_MANIFEST))
            .unwrap();
    let protected = crate::floor_guard::register::ProtectedFiles::parse(&protected_toml).unwrap();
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
            crate::tree::slashed(
                harness
                    .src_path
                    .canonicalize()
                    .unwrap()
                    .strip_prefix(&root)
                    .unwrap(),
            )
        })
        .filter(|harness| !protected.is_gate_file(harness))
        .collect();

    assert_eq!(unlisted, Vec::<String>::new());
}

/// All `BuildProfile::Bench` families compile in one unified
/// `cargo build --profile bench` command with distinct example names and
/// deduplicated packages plus `BENCH_FEATURE_UNIFIER_PACKAGE`.
#[test]
fn bench_batch_command_builds_all_families_in_one_invocation_with_distinct_examples() {
    let families = [&B1, &B2, &B3, &B4];
    let cmd = build_bench_batch_command(&families, OsStr::new("cargo"));
    let args: Vec<&OsStr> = cmd.get_args().collect();

    assert!(
        args.windows(2)
            .any(|pair| pair == [OsStr::new("--profile"), OsStr::new("bench")]),
        "batch build must use --profile bench: {args:?}"
    );
    let packages = selected_packages(&args);
    let unique_packages: BTreeSet<&str> = packages.iter().map(String::as_str).collect();
    assert_eq!(
        packages.len(),
        unique_packages.len(),
        "batch build must deduplicate -p packages: {packages:?}"
    );
    for expected in [
        B1.package,
        B2.package,
        B3.package,
        B4.package,
        BENCH_FEATURE_UNIFIER_PACKAGE,
    ] {
        assert!(
            unique_packages.contains(expected),
            "batch build must select {expected}: {packages:?}"
        );
    }

    let examples: Vec<String> = args
        .windows(2)
        .filter(|pair| pair[0] == OsStr::new("--example"))
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect();
    let unique_examples: BTreeSet<&str> = examples.iter().map(String::as_str).collect();
    assert_eq!(
        examples.len(),
        families.len(),
        "batch build must request one --example per family: {examples:?}"
    );
    assert_eq!(
        unique_examples.len(),
        families.len(),
        "every Bench family must have a distinct example name: {examples:?}"
    );
    for family in families {
        assert!(
            unique_examples.contains(family.target),
            "batch build must include --example {}: {examples:?}",
            family.target
        );
    }
    assert!(
        cmd.get_envs()
            .any(|(name, value)| name == CALLGRIND_NAMES_VARIABLE && value.is_none()),
        "batch bench build must clear {CALLGRIND_NAMES_VARIABLE}"
    );
}

/// `ci/preserved-target-dirs.txt` preserves `goodfetch_callgrind_names`,
/// `simulation`, and `tests` (`target/tests/trybuild`) across gate checkouts.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "reading tracked repo registry in a unit test; the blocking-fs ban targets async crates (STYLE.md)"
)]
fn preserved_target_dirs_includes_callgrind_names_simulation_and_tests() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let raw = std::fs::read_to_string(root.join("ci/preserved-target-dirs.txt")).unwrap();
    let entries: BTreeSet<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    for required in ["goodfetch_callgrind_names", "simulation", "tests"] {
        assert!(
            entries.contains(required),
            "ci/preserved-target-dirs.txt must include {required}: {entries:?}"
        );
    }
}

/// `RunMode::Deep` plans Build 1 (`B1` under `BenchCallgrindNames`), Build 2
/// (`B1`, `B3`, `B4` under unified `--profile bench`), and a single merged B3
/// Valgrind prebuild for `["heap", "instructions"]` after Build 2, honoring
/// `--plant` narrowing when set.
#[test]
fn deep_build_plan_partitions_callgrind_names_bench_batch_and_b3_prebuild() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let register = crate::register::manifest::QualityRegister::read(&root).unwrap();

    let deep_args = Arguments {
        deep: true,
        ..Arguments::default()
    };
    let rows = select_rows(&deep_args, RunMode::Deep, &register);
    let plan = deep_args.build_plan(&rows, RunMode::Deep, &register);

    let names = |families: &[&super::Family]| -> Vec<&str> {
        families.iter().map(|family| family.name).collect()
    };
    assert!(
        plan.dev_families.is_empty(),
        "RunMode::Deep must not schedule dev builds: {:?}",
        names(&plan.dev_families)
    );
    assert_eq!(
        names(&plan.valgrind_example_families),
        vec!["B1"],
        "Build 1 must build B1 under BenchCallgrindNames"
    );
    assert_eq!(
        names(&plan.bench_families),
        vec!["B1", "B3", "B4"],
        "Build 2 must batch B1, B3, and B4 under --profile bench"
    );
    let prebuilds: Vec<(&str, Vec<&str>)> = plan
        .valgrind_bench_prebuilds
        .iter()
        .map(|(family, targets)| (family.name, targets.clone()))
        .collect();
    assert_eq!(
        prebuilds,
        vec![("B3", vec!["heap", "instructions"])],
        "B3 must prebuild both heap and instructions targets in sorted order"
    );

    // `--plant` narrows B3's prebuild to only the planted row's target.
    let planted_args = Arguments {
        deep: true,
        plant: Some("E1.instructions".to_owned()),
        ..Arguments::default()
    };
    let planted_plan = planted_args.build_plan(&rows, RunMode::Deep, &register);
    let planted_prebuilds: Vec<(&str, Vec<&str>)> = planted_plan
        .valgrind_bench_prebuilds
        .iter()
        .map(|(family, targets)| (family.name, targets.clone()))
        .collect();
    assert_eq!(
        planted_prebuilds,
        vec![("B3", vec!["instructions"])],
        "--plant E1.instructions must narrow B3 prebuild to instructions only"
    );

    // Planting a non-Valgrind-benchmark row schedules no B3 Valgrind prebuild.
    let planted_example_args = Arguments {
        deep: true,
        plant: Some("F1.clean_up_instructions".to_owned()),
        ..Arguments::default()
    };
    let planted_example_plan = planted_example_args.build_plan(&rows, RunMode::Deep, &register);
    assert!(
        planted_example_plan.valgrind_bench_prebuilds.is_empty(),
        "planting a non-Valgrind-benchmark row must schedule no B3 prebuild"
    );
}

/// `valgrind_bench_prebuild_command` builds all selected B3 bench targets in
/// one `cargo bench --no-run` command with the exact same feature-unifier
/// package selection and `GOODFETCH_CALLGRIND_NAMES` removal as
/// `valgrind_bench_command`.
#[test]
fn valgrind_bench_prebuild_command_uses_exact_packages_targets_and_clears_callgrind_names() {
    let root = Path::new("/tmp/root");
    let gungraun_home = Path::new("/tmp/root/target/counts/gungraun");
    let cmd = valgrind_bench_prebuild_command(
        &B3,
        &["heap", "instructions"],
        gungraun_home,
        root,
        OsStr::new("cargo"),
    );
    let args: Vec<&str> = cmd
        .get_args()
        .map(|arg| arg.to_str().expect("UTF-8 cargo arg"))
        .collect();
    assert_eq!(
        args,
        vec![
            "bench",
            "--locked",
            "--package",
            "goodfetch-engine",
            "--package",
            BENCH_FEATURE_UNIFIER_PACKAGE,
            "--bench",
            "heap",
            "--bench",
            "instructions",
            "--no-run",
        ],
        "unexpected valgrind_bench_prebuild_command args"
    );
    assert_eq!(cmd.get_current_dir(), Some(root));
    assert!(
        cmd.get_envs().any(
            |(name, value)| name == "GUNGRAUN_HOME" && value == Some(gungraun_home.as_os_str())
        ),
        "valgrind bench prebuild command must set GUNGRAUN_HOME"
    );
    assert!(
        cmd.get_envs()
            .any(|(name, value)| name == CALLGRIND_NAMES_VARIABLE && value.is_none()),
        "valgrind bench prebuild command must clear {CALLGRIND_NAMES_VARIABLE}"
    );
}

#[test]
fn parallel_cargo_build_jobs_splits_evenly_without_oversubscribing() {
    // Below 8 cores: do not halve; run Build 2 then Build 1 sequentially at full width.
    assert_eq!(parallel_cargo_build_jobs(None, Some(7), 32), None);
    assert_eq!(parallel_cargo_build_jobs(Some("6"), Some(8), 32), None);
    assert_eq!(parallel_cargo_build_jobs(None, None, 4), None);
    assert_eq!(parallel_cargo_build_jobs(Some("1"), None, 8), None);
    assert_eq!(parallel_cargo_build_jobs(None, Some(1), 8), None);
    assert_eq!(
        parallel_cargo_build_jobs(Some("invalid"), Some(4), 32),
        None
    );
    // At >= 8 cores (including Lane M's 8 cores): split evenly across Build 1 and Build 2.
    assert_eq!(parallel_cargo_build_jobs(None, Some(8), 32), Some(4));
    assert_eq!(parallel_cargo_build_jobs(Some("8"), Some(8), 32), Some(4));
    assert_eq!(parallel_cargo_build_jobs(Some("16"), Some(8), 32), Some(4));
    assert_eq!(parallel_cargo_build_jobs(None, None, 10), Some(5));
    assert_eq!(
        parallel_cargo_build_jobs(Some("invalid"), Some(8), 32),
        Some(4)
    );
    assert_eq!(parallel_cargo_build_jobs(None, Some(16), 32), Some(8));
    assert_eq!(
        parallel_cargo_build_jobs(Some("32"), Some(24), 32),
        Some(12)
    );
    assert_eq!(
        parallel_cargo_build_jobs(Some("20"), Some(32), 32),
        Some(10)
    );
    assert_eq!(parallel_cargo_build_jobs(None, None, 32), Some(16));
    assert_eq!(
        parallel_cargo_build_jobs(Some("invalid"), Some(16), 32),
        Some(8)
    );
}

/// `run_parallel_builds` executes both branches concurrently inside
/// `std::thread::scope` and returns both results on success.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous concurrency test polling a rendezvous flag with bounded sleep"
)]
#[expect(
    clippy::disallowed_types,
    reason = "synchronous xtask unit test outside loom-tested async crates (ADR 0060)"
)]
fn run_parallel_builds_executes_both_branches_concurrently() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let first_entered = AtomicBool::new(false);
    let second_entered = AtomicBool::new(false);
    let wait_for = |flag: &AtomicBool, label: &str| -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !flag.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                anyhow::bail!("timed out waiting for {label} (branches did not overlap)");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    };

    let (a, b) = run_parallel_builds(
        |_cancel| {
            first_entered.store(true, Ordering::Release);
            wait_for(&second_entered, "second branch")?;
            Ok("build-1")
        },
        |_cancel| {
            second_entered.store(true, Ordering::Release);
            wait_for(&first_entered, "first branch")?;
            Ok("build-2")
        },
    )
    .expect("concurrent branches must both succeed");
    assert_eq!((a, b), ("build-1", "build-2"));
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous Unix process-group kill test helper in xtask (STYLE.md)"
)]
#[expect(
    unsafe_code,
    reason = "probes whether the grandchild PID was terminated via libc::kill(pid, 0)"
)]
fn assert_fail_fast_kills_grandchild(fail_first: bool) {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let started = dir.path().join("started");
    let script = format!(
        "sleep 60 & echo $! > '{}' && touch '{}' && wait",
        pid_file.display(),
        started.display()
    );
    let root_msg = if fail_first {
        "simulated root error in build 1"
    } else {
        "simulated root error in build 2"
    };
    let wait_and_fail = || -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.is_file() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for marker {}",
                started.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("{root_msg}")
    };
    let run_sleeper = |cancel: &std::sync::atomic::AtomicBool| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        run_cancellable_stdout(&mut cmd, cancel, "sibling build").map(|_| ())
    };

    let start = Instant::now();
    let err = if fail_first {
        run_parallel_builds(|_| wait_and_fail(), run_sleeper)
    } else {
        run_parallel_builds(run_sleeper, |_| wait_and_fail())
    }
    .expect_err("root failure must fail the parallel build");

    assert!(
        start.elapsed() < Duration::from_secs(5),
        "fail-fast must abort sibling quickly, took {:?}",
        start.elapsed()
    );
    assert!(
        err.to_string().contains(root_msg),
        "root error must win over sibling cancellation error: {err:#}"
    );
    let grandchild_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // SAFETY: signal 0 only tests whether `grandchild_pid` still exists.
        if unsafe { libc::kill(grandchild_pid, 0) } != 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild pid {grandchild_pid} survived sibling process-group kill"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// On first build failure, `run_parallel_builds` sets `cancel`, kills the
/// sibling's entire child process group (`process_group(0)` + `SIGKILL`,
/// including grandchildren), and returns the root error rather than the
/// sibling's cancellation error regardless of which branch failed.
#[cfg(unix)]
#[rstest::rstest]
#[case::build_2_fails(false)]
#[case::build_1_fails(true)]
fn run_parallel_builds_fail_fast_kills_sibling_process_group_and_returns_root_error(
    #[case] fail_first: bool,
) {
    assert_fail_fast_kills_grandchild(fail_first);
}

/// `run_cancellable_stdout` drains stdout concurrently with waiting so output
/// larger than a typical OS pipe buffer (> 64 KiB) completes without deadlock.
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous Unix stdout drain test in xtask (STYLE.md)"
)]
#[expect(
    clippy::disallowed_types,
    reason = "synchronous xtask unit test outside loom-tested async crates (ADR 0060)"
)]
fn run_cancellable_stdout_drains_large_output_without_deadlock() {
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    let cancel = AtomicBool::new(false);
    let mut cmd = Command::new("sh");
    // Emit 131_072 bytes (128 KiB), exceeding Linux's default 64 KiB pipe buffer.
    cmd.args([
        "-c",
        "dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'x'",
    ]);
    let (status, bytes) =
        run_cancellable_stdout(&mut cmd, &cancel, "large stdout test").expect("must succeed");
    assert!(status.success());
    assert_eq!(bytes.len(), 128 * 1024);
}
