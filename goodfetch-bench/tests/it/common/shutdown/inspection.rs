//! A failed inspection must retain and clean every member already identified.

use std::fs;

use goodfetch_bench::competitor::{LifecycleKind, resolve_executable_on_path};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::{install, service_with_responses};
use crate::common::driver::validate;

#[rstest]
#[case::containers(
    LifecycleKind::Cold, 1,
    json!({"containers": "inspect-containers", "pods": ["one", "two", "two"],
           "pod=one": ["a", "b"], "pod=two": ["b", "c"]}),
    "inspect-containers", 3, &["rm -f --volumes -t 0 a b c", "pod rm -f -t 0 one two"]
)]
#[case::pods(
    LifecycleKind::Warm, 2,
    json!({"containers": ["a", "a"], "pods": "inspect-pods"}),
    "inspect-pods", 1, &["rm -f --volumes -t 0 a"]
)]
#[case::second_member(
    LifecycleKind::Cold, 1,
    json!({"containers": ["a"], "pods": ["one", "two"],
           "pod=one": ["a", "b"], "pod=two": "inspect-member"}),
    "inspect-member", 2, &["rm -f --volumes -t 0 a b", "pod rm -f -t 0 one two"]
)]
#[case::first_member(
    LifecycleKind::Warm, 2,
    json!({"pods": ["one", "two"], "pod=one": "inspect-member", "pod=two": ["c"]}),
    "inspect-member", 2, &["rm -f --volumes -t 0 c", "pod rm -f -t 0 one two"]
)]
#[case::both_lists(
    LifecycleKind::Cold, 1,
    json!({"containers": "inspect-containers", "pods": "inspect-pods"}),
    "inspect-pods", 0, &[]
)]
fn partial_inspection_stops_dispatch_and_removes_known_members(
    #[case] first: LifecycleKind,
    #[case] jobs: u32,
    #[case] responses: Value,
    #[case] diagnostic: &str,
    #[case] survivors: u32,
    #[case] removals: &[&str],
) {
    let env = TestEnv::new();
    let bin = env.folder().join("bin");
    let env = env.with_variable("PATH", bin.to_str().unwrap());
    let dir = env.folder();
    let python = resolve_executable_on_path("python3").unwrap();
    install(dir, &python, "clean");
    service_with_responses(dir, &bin, first, Some(responses));

    let report = validate(
        &env,
        "shutdown",
        dir,
        &["--scenario", "raw", "--smoke-pages", "7"],
    );

    let [cell] = report.scenarios.as_slice() else {
        panic!("expected dispatch to stop after the first lifecycle: {report:?}");
    };
    assert!(!report.passed);
    assert_eq!(cell.lifecycle, first);
    assert_eq!(cell.jobs_checked, jobs);
    assert_eq!(cell.surviving_children, survivors);
    let detail = cell.teardown_error.as_ref().unwrap();
    assert!(detail.contains(diagnostic), "{detail}");
    assert!(detail.contains("goodfetch.bench.run="), "{detail}");
    assert!(cell.violations.contains(detail));
    assert_eq!(report.violations, std::slice::from_ref(detail));
    let log = fs::read_to_string(bin.join("podman.log")).unwrap();
    let commands = log
        .lines()
        .filter(|line| line.contains("rm "))
        .collect::<Vec<_>>();
    assert_eq!(commands, removals, "{log}");
}
