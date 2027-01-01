//! A failed inspection must retain its evidence and clean only eligible members.

use std::fs;
use std::path::{Path, PathBuf};

use goodfetch_bench::MicroError;
use goodfetch_bench::competitor::{LifecycleKind, resolve_executable_on_path};
use goodfetch_bench::container_pod::{ContainerPodError, ContainerRunLabelGuard, ContainerRuntime};
use goodfetch_bench::validate::ValidateReport;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::{install, install_driver, install_runtime, service_with_responses};
use crate::common::driver::{PYTHON, python_controller, validate};
use crate::compare_two_axis_pgo::teardown::{retained, run_shutdown_campaign};

fn validate_service(env: &TestEnv) -> ValidateReport {
    validate(
        env,
        "shutdown",
        env.folder(),
        &["--scenario", "raw", "--smoke-pages", "7"],
    )
}

const CONTAINER: &str = "123456abcdef0000000000000000000000000000000000000000000000000000";
const SAME_PREFIX: &str = "123456abcdef1111111111111111111111111111111111111111111111111111";
const SIBLING: &str = "bbbbbbbbbbbb0000000000000000000000000000000000000000000000000000";
const POD: &str = "1111111111110000000000000000000000000000000000000000000000000000";
const OTHER_POD: &str = "2222222222220000000000000000000000000000000000000000000000000000";
const UNLISTED_POD: &str = "3333333333330000000000000000000000000000000000000000000000000000";
const NETWORK: &str = "dddddddddddd0000000000000000000000000000000000000000000000000000";

fn prefix_peers(owned_parent: Option<&str>, foreign_parent: Option<&str>) -> Value {
    let inspected = |id: &str, label: &str, parent: Option<&str>| {
        let mut item = json!({"Id": id, "Config": {"Labels": {"goodfetch.bench.run": label}}});
        if let Some(parent) = parent {
            item["Pod"] = json!(parent);
        }
        [item]
    };
    json!({
        "containers": {"stdout": format!("{CONTAINER}\n"), "stderr": "list interrupted"},
        "pods": [POD, OTHER_POD],
        (format!("pod={POD}")): {"stdout": "123456abcdef\n", "stderr": "members interrupted"},
        (format!("pod={OTHER_POD}")): [CONTAINER],
        "container inspect 123456abcdef": inspected(SAME_PREFIX, "this-run", owned_parent),
        (format!("container inspect {CONTAINER}")): inspected(CONTAINER, "other-run", foreign_parent)
    })
}

fn interrupted_member(known: &[&str], member: &str) -> Value {
    json!({
        "containers": known,
        "pods": ["111111111111", "222222222222"],
        "pod=111111111111": {"stdout": format!("{member}\n"), "stderr": "members interrupted"},
        (format!("container inspect {member}")): "lookup unavailable"
    })
}

const BOTH_PODS_PROTECTED: &[&str] = &[
    "list interrupted",
    "members interrupted",
    "conflict",
    "skipped pod 111111111111",
    "skipped pod 222222222222",
];
const ONLY_OWNED_PEER_REMOVED: &[&str] = &[
    "container inspect 123456abcdef",
    "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000",
    "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111",
];

#[rstest]
#[case::confirmed_container(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "this-run"}}
        }]
    }),
    1, &["list interrupted", "19"],
    &[
        "container inspect 123456abcdef",
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000"
    ]
)]
#[case::confirmed_pod_and_interrupted_members(
    ContainerRuntime::Podman,
    json!({
        "pods": {"stdout": "111111111111\n", "stderr": "pods interrupted"},
        "pod inspect 111111111111": [{
            "Id": POD, "State": "Running", "Labels": {"goodfetch.bench.run": "this-run"}
        }],
        (format!("pod={POD}")): {"stdout": "123456abcdef\n", "stderr": "members interrupted"},
        "container inspect 123456abcdef": [{"Id": CONTAINER, "Pod": POD, "Config": {"Labels": null}}]
    }),
    1, &["pods interrupted", "members interrupted"],
    &[
        "pod inspect 111111111111",
        "container inspect 123456abcdef",
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 1111111111110000000000000000000000000000000000000000000000000000"
    ]
)]
#[case::confirmed_network_is_not_a_container(
    ContainerRuntime::Docker,
    json!({
        "networks": {"stdout": "dddddddddddd\ndddddddddddd\n", "tail": [255], "stderr": "network interrupted"},
        "network inspect dddddddddddd": [{
            "Id": NETWORK, "Driver": "bridge", "Labels": {"goodfetch.bench.run": "this-run"}
        }]
    }),
    0, &["network interrupted"],
    &[
        "network inspect dddddddddddd",
        "network rm dddddddddddd0000000000000000000000000000000000000000000000000000"
    ]
)]
#[case::empty_failure(
    ContainerRuntime::Podman,
    json!({"containers": {"stdout": "", "stderr": "list interrupted"}}),
    0, &["list interrupted"], &[]
)]
#[case::no_arguments_from_text_or_fragments(
    ContainerRuntime::Podman,
    json!({
        "containers": {
            "stdout": "--all\n123456abcdef note\n123456abcde\n123456abcdef0\n 123456abcdef\n123456abcdef",
            "stderr": "list interrupted"
        },
        "pods": {"stdout": "111111111111", "tail": [255, 10], "stderr": "pods interrupted"}
    }),
    0, &["list interrupted", "pods interrupted"], &[]
)]
#[case::failed_proof_and_failed_sibling(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "container inspect 123456abcdef": "lookup unavailable",
        "pods": "pods interrupted"
    }),
    0, &["list interrupted", "lookup unavailable", "pods interrupted"],
    &["container inspect 123456abcdef"]
)]
#[case::wrong_run_and_missing_label(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "this-run-extra"}}
        }],
        "pods": {"stdout": "111111111111\n", "stderr": "pods interrupted"},
        "pod inspect 111111111111": [{"Id": POD, "State": "Running"}]
    }),
    0, &["list interrupted", "pods interrupted"],
    &["pod inspect 111111111111", "container inspect 123456abcdef"]
)]
#[case::unrelated_identity(
    ContainerRuntime::Docker,
    json!({
        "containers": {"stdout": "aaaaaaaaaaaa\n", "stderr": "list interrupted"},
        "container inspect aaaaaaaaaaaa": [{
            "Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "this-run"}}
        }]
    }),
    0, &["list interrupted"], &["container inspect aaaaaaaaaaaa"]
)]
#[case::wrong_kind_does_not_hide_healthy_sibling(
    ContainerRuntime::Podman,
    json!({
        "containers": ["aaaaaaaaaaaa"],
        "pods": {"stdout": "111111111111\n", "stderr": "pods interrupted"},
        "pod inspect 111111111111": [{
            "Id": POD, "Driver": "bridge", "Labels": {"goodfetch.bench.run": "this-run"}
        }]
    }),
    1, &["pods interrupted"],
    &["pod inspect 111111111111", "rm -f --volumes -t 0 aaaaaaaaaaaa"]
)]
#[case::conflicting_label_on_a_pod_member(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "pods": [POD],
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Pod": POD, "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }]
    }),
    1, &["list interrupted", "conflict", "skipped pod"],
    &["container inspect 123456abcdef"]
)]
#[case::ambiguous_confirmation(
    ContainerRuntime::Docker,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "container inspect 123456abcdef": [
            {"Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "this-run"}}},
            {"Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}}
        ]
    }),
    0, &["list interrupted"], &["container inspect 123456abcdef"]
)]
#[case::removal_errors_retain_listing_failure(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "pods": ["111111111111"],
        "pod=111111111111": [CONTAINER],
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Pod": POD, "Config": {"Labels": {"goodfetch.bench.run": "this-run"}}
        }],
        (format!("rm -f --volumes -t 0 {CONTAINER}")): "container removal failed",
        "pod rm -f -t 0 111111111111": "pod removal failed"
    }),
    1, &["list interrupted", "container removal failed", "pod removal failed"],
    &[
        "container inspect 123456abcdef",
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 111111111111"
    ]
)]
#[case::healthy_overlap(
    ContainerRuntime::Podman,
    json!({
        "containers": ["123456abcdef"],
        "pods": ["111111111111"],
        "pod=111111111111": [CONTAINER, CONTAINER]
    }),
    1, &[],
    &[
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 111111111111"
    ]
)]
#[case::confirmed_member_conflicts_with_successful_pod_listing(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "pods": ["111111111111"],
        "pod=111111111111": [CONTAINER, "123456abcdef", "aaaaaaaaaaaa"],
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Pod": POD,
            "Config": {"Labels": {"goodfetch.bench.run": "other-run", "other-key": "other-value"}}
        }]
    }),
    1, &["list interrupted", "conflict", "skipped pod"],
    &["container inspect 123456abcdef", "rm -f --volumes -t 0 aaaaaaaaaaaa"]
)]
#[case::missing_parent_preserves_only_the_listed_pod(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "pods": ["111111111111", "222222222222"],
        "pod=111111111111": [CONTAINER, "aaaaaaaaaaaa"],
        "pod=222222222222": [SAME_PREFIX],
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }],
        (format!("rm -f --volumes -t 0 {SAME_PREFIX} aaaaaaaaaaaa")): "member removal failed",
        "pod rm -f -t 0 222222222222": "pod removal failed"
    }),
    2, &["list interrupted", "conflict", "skipped pod 111111111111", "member removal failed", "pod removal failed"],
    &[
        "container inspect 123456abcdef",
        "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111 aaaaaaaaaaaa",
        "pod rm -f -t 0 222222222222"
    ]
)]
#[case::empty_parent_with_short_listed_member(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": format!("{CONTAINER}\n"), "stderr": "list interrupted"},
        "pods": [POD],
        (format!("pod={POD}")): ["123456abcdef"],
        (format!("container inspect {CONTAINER}")): [{
            "Id": CONTAINER, "Pod": "", "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }]
    }),
    1, &["list interrupted", "conflict", "skipped pod 111111111111"],
    &["container inspect 123456abcdef0000000000000000000000000000000000000000000000000000"]
)]
#[case::invalid_parent_after_interrupted_membership(
    ContainerRuntime::Podman,
    json!({
        "pods": ["111111111111", "222222222222"],
        "pod=111111111111": {"stdout": "123456abcdef\n", "stderr": "members interrupted"},
        "pod=222222222222": {"stdout": "123456abcdef", "stderr": "incomplete record"},
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Pod": "invalid", "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }]
    }),
    2, &["members interrupted", "incomplete record", "conflict", "skipped pod 111111111111"],
    &["container inspect 123456abcdef", "pod rm -f -t 0 222222222222"]
)]
#[case::contradictory_parent_protects_both_implicated_pods(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "pods": ["111111111111", "222222222222", "333333333333"],
        "pod=111111111111": [CONTAINER, "123456abcdef"],
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Pod": "222222222222", "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }]
    }),
    3, &["list interrupted", "conflict", "skipped pod 111111111111", "skipped pod 222222222222"],
    &["container inspect 123456abcdef", "pod rm -f -t 0 333333333333"]
)]
#[case::full_candidate_does_not_confirm_a_different_short_candidate(
    ContainerRuntime::Podman,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "pods": ["111111111111", "222222222222"],
        "pod=111111111111": [CONTAINER],
        "pod=222222222222": {"stdout": format!("{SAME_PREFIX}\n"), "stderr": "members interrupted"},
        "container inspect 123456abcdef": [{
            "Id": CONTAINER, "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }],
        (format!("container inspect {SAME_PREFIX}")): [{
            "Id": SAME_PREFIX, "Config": {"Labels": {"goodfetch.bench.run": "this-run"}}
        }]
    }),
    2, &["list interrupted", "members interrupted", "conflict", "skipped pod 111111111111"],
    &[
        "container inspect 123456abcdef",
        "container inspect 123456abcdef1111111111111111111111111111111111111111111111111111",
        "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111",
        "pod rm -f -t 0 222222222222"
    ]
)]
#[case::confirmed_short_member_has_a_distinct_parent_from_its_foreign_peer(
    ContainerRuntime::Podman, prefix_peers(Some(POD), Some(OTHER_POD)),
    2, &["list interrupted", "members interrupted", "conflict", "skipped pod 222222222222"],
    &[
        "container inspect 123456abcdef",
        "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000",
        "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111",
        "pod rm -f -t 0 1111111111110000000000000000000000000000000000000000000000000000"
    ]
)]
#[case::missing_owned_parent_preserves_the_short_listing(
    ContainerRuntime::Podman,
    prefix_peers(None, Some(OTHER_POD)),
    2,
    BOTH_PODS_PROTECTED,
    ONLY_OWNED_PEER_REMOVED
)]
#[case::contradictory_owned_parent_preserves_the_short_listing(
    ContainerRuntime::Podman,
    prefix_peers(Some(OTHER_POD), Some(OTHER_POD)),
    2,
    BOTH_PODS_PROTECTED,
    ONLY_OWNED_PEER_REMOVED
)]
#[case::short_owned_parent_preserves_the_short_listing(
    ContainerRuntime::Podman, {
        let mut responses = prefix_peers(Some("111111111111"), Some(OTHER_POD));
        responses["pods"] = json!(["111111111111", OTHER_POD]);
        responses["pod=111111111111"] = responses[format!("pod={POD}")].take();
        responses
    },
    2, BOTH_PODS_PROTECTED, ONLY_OWNED_PEER_REMOVED
)]
#[case::missing_foreign_parent_preserves_the_short_listing(
    ContainerRuntime::Podman,
    prefix_peers(Some(POD), None),
    2,
    BOTH_PODS_PROTECTED,
    ONLY_OWNED_PEER_REMOVED
)]
#[case::contradictory_foreign_parent_preserves_the_short_listing(
    ContainerRuntime::Podman,
    prefix_peers(Some(POD), Some(UNLISTED_POD)),
    2,
    BOTH_PODS_PROTECTED,
    ONLY_OWNED_PEER_REMOVED
)]
#[case::short_foreign_parent_preserves_the_short_listing(
    ContainerRuntime::Podman, {
        let mut responses = prefix_peers(Some(POD), Some("222222222222"));
        responses["pods"] = json!([POD, "222222222222"]);
        responses["pod=222222222222"] = json!([CONTAINER]);
        responses
    },
    2, BOTH_PODS_PROTECTED, ONLY_OWNED_PEER_REMOVED
)]
#[case::unlisted_foreign_member_preserves_the_short_listing(
    ContainerRuntime::Podman, {
        let mut responses = prefix_peers(Some(POD), Some(OTHER_POD));
        responses[format!("pod={OTHER_POD}")] = json!([]);
        responses
    },
    2, BOTH_PODS_PROTECTED, ONLY_OWNED_PEER_REMOVED
)]
#[case::explicit_full_conflict_beside_a_resolved_short_member_protects_both_pods(
    ContainerRuntime::Podman, {
        let mut responses = prefix_peers(Some(POD), Some(OTHER_POD));
        responses[format!("pod={POD}")]["stdout"] = json!(format!("123456abcdef\n{CONTAINER}\n"));
        responses
    },
    2, BOTH_PODS_PROTECTED, ONLY_OWNED_PEER_REMOVED
)]
#[case::failed_short_inspection_preserves_both_listings(
    ContainerRuntime::Podman, {
        let mut responses = prefix_peers(Some(POD), Some(OTHER_POD));
        responses["container inspect 123456abcdef"] = json!("lookup unavailable");
        responses
    },
    2, &[
        "list interrupted", "members interrupted", "lookup unavailable", "conflict",
        "skipped pod 111111111111", "skipped pod 222222222222"
    ],
    &[
        "container inspect 123456abcdef",
        "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000"
    ]
)]
#[case::unconfirmed_sibling_survives_resolution_of_distinct_prefix_peers(
    ContainerRuntime::Podman, {
        let mut responses = prefix_peers(Some(POD), Some(OTHER_POD));
        responses["containers"]["stdout"] = json!(format!("{CONTAINER}\n{SIBLING}\n"));
        responses[format!("pod={POD}")]["stdout"] = json!(format!("123456abcdef\n{SIBLING}\n{SIBLING}\n"));
        responses[format!("container inspect {SIBLING}")] = json!("sibling unavailable");
        responses
    },
    2, &[
        "list interrupted", "members interrupted", "sibling unavailable", "conflict",
        "skipped pod 222222222222"
    ],
    &[
        "container inspect 123456abcdef",
        "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000",
        "container inspect bbbbbbbbbbbb0000000000000000000000000000000000000000000000000000",
        "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111"
    ]
)]
#[case::known_full_id_cannot_confirm_an_interrupted_short_record(
    ContainerRuntime::Podman, interrupted_member(&[CONTAINER], "123456abcdef"),
    2, &["members interrupted", "lookup unavailable"],
    &[
        "container inspect 123456abcdef",
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 222222222222"
    ]
)]
#[case::known_short_id_cannot_confirm_an_interrupted_full_record(
    ContainerRuntime::Podman, interrupted_member(&["123456abcdef"], CONTAINER),
    2, &["members interrupted", "lookup unavailable"],
    &[
        "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000",
        "rm -f --volumes -t 0 123456abcdef",
        "pod rm -f -t 0 222222222222"
    ]
)]
#[case::exact_short_confirmation_survives_alias_deduplication(
    ContainerRuntime::Podman, interrupted_member(&[CONTAINER, "123456abcdef"], "123456abcdef"),
    2, &["members interrupted", "lookup unavailable"],
    &[
        "container inspect 123456abcdef",
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 111111111111 222222222222"
    ]
)]
#[case::exact_full_confirmation_and_an_unterminated_sibling_allow_pod_removal(
    ContainerRuntime::Podman, {
        let mut responses = interrupted_member(&[CONTAINER], CONTAINER);
        responses["pod=111111111111"]["stdout"] = json!(format!("{CONTAINER}\n{SIBLING}"));
        responses
    },
    2, &["members interrupted", "lookup unavailable"],
    &[
        "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000",
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 111111111111 222222222222"
    ]
)]
#[case::wrong_inspected_id_protects_every_pod_listing_the_same_member(
    ContainerRuntime::Podman, {
        let mut responses = interrupted_member(&[SAME_PREFIX], CONTAINER);
        responses["pod=222222222222"] =
            json!({"stdout": format!("{CONTAINER}\n"), "stderr": "second interrupted"});
        responses[format!("container inspect {CONTAINER}")] = json!([{
            "Id": SAME_PREFIX, "Config": {"Labels": {"goodfetch.bench.run": "this-run"}}
        }]);
        responses
    },
    2, &["members interrupted", "second interrupted", "unconfirmed ID"],
    &[
        "container inspect 123456abcdef0000000000000000000000000000000000000000000000000000",
        "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111"
    ]
)]
fn guard_removes_only_confirmed_members(
    #[case] runtime: ContainerRuntime,
    #[case] responses: Value,
    #[case] survivors: u32,
    #[case] diagnostics: &[&str],
    #[case] expected_actions: &[&str],
) {
    python_controller(|| {
        let bin = std::env::current_dir().unwrap().join("bin");
        assert_eq!(std::env::var_os("PATH").unwrap(), bin.as_os_str());
        let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
        install_runtime(&bin, &python, runtime, &responses);

        let result = ContainerRunLabelGuard::new("this-run").verify_and_cleanup();

        match result {
            Ok(observed) if diagnostics.is_empty() => assert_eq!(observed, survivors),
            Err(ContainerPodError::InspectionFailed {
                survivors: observed,
                detail,
            }) if !diagnostics.is_empty() => {
                assert_eq!(observed, survivors, "{detail}");
                for diagnostic in diagnostics {
                    assert!(detail.contains(diagnostic), "{detail}");
                }
                assert_eq!(
                    detail.matches("skipped pod ").count(),
                    diagnostics
                        .iter()
                        .filter(|d| d.starts_with("skipped pod"))
                        .count(),
                    "{detail}"
                );
                assert!(!detail.contains("other-run") && !detail.contains("other-key"));
                assert!(!detail.contains("other-value"));
            }
            other => panic!("unexpected inspection result: {other:?}"),
        }
        let log = fs::read_to_string(bin.join(runtime.binary()).with_extension("log")).unwrap();
        assert_eq!(
            log.matches("--filter label=goodfetch.bench.run=this-run")
                .count(),
            2,
            "{log}"
        );
        let actions = log
            .lines()
            .filter(|line| !line.contains(" --filter "))
            .collect::<Vec<_>>();
        assert_eq!(actions, expected_actions, "{log}");
    });
}

fn interrupted_peer_listings(owned: &str) -> Value {
    json!({
        "pods": [POD, OTHER_POD],
        (format!("pod={POD}")): {"stdout": format!("{CONTAINER}\n"), "stderr": "first interrupted"},
        (format!("pod={OTHER_POD}")): {"stdout": format!("{owned}\n"), "stderr": "second interrupted"},
        (format!("container inspect {CONTAINER}")): [{
            "Id": CONTAINER, "Pod": POD, "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }],
        (format!("container inspect {owned}")): [{
            "Id": SAME_PREFIX, "Pod": OTHER_POD, "Config": {"Labels": null}
        }]
    })
}

fn unconfirmed_sibling() -> Value {
    let mut responses = interrupted_peer_listings("123456abcdef");
    responses[format!("pod={OTHER_POD}")]["stdout"] = json!(format!("123456abcdef\n{SIBLING}\n"));
    responses[format!("container inspect {SIBLING}")] = json!("sibling unavailable");
    responses
}

const SIBLING_DIAGNOSTICS: &[&str] = &[
    "first interrupted",
    "second interrupted",
    "conflict",
    "skipped pod 111111111111",
    "sibling unavailable",
];
const OWNED_PEER_REMOVED: &[&str] =
    &["rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111"];

const SECOND_POD_REMOVED: &[&str] = &[
    "rm -f --volumes -t 0 123456abcdef1111111111111111111111111111111111111111111111111111",
    "pod rm -f -t 0 2222222222220000000000000000000000000000000000000000000000000000",
];

#[rstest]
#[case::containers(
    LifecycleKind::Cold, 1,
    json!({
        "containers": "inspect-containers",
        "pods": ["111111111111", "222222222222", "222222222222"],
        "pod=111111111111": ["aaaaaaaaaaaa", "bbbbbbbbbbbb"],
        "pod=222222222222": ["bbbbbbbbbbbb", "cccccccccccc"]
    }),
    &["inspect-containers"], 3, &[
        "rm -f --volumes -t 0 aaaaaaaaaaaa bbbbbbbbbbbb cccccccccccc",
        "pod rm -f -t 0 111111111111 222222222222"
    ]
)]
#[case::pods(
    LifecycleKind::Warm, 2,
    json!({"containers": ["aaaaaaaaaaaa", "aaaaaaaaaaaa"], "pods": "inspect-pods"}),
    &["inspect-pods"], 1, &["rm -f --volumes -t 0 aaaaaaaaaaaa"]
)]
#[case::second_member(
    LifecycleKind::Cold, 1,
    json!({
        "containers": ["aaaaaaaaaaaa"], "pods": ["111111111111", "222222222222"],
        "pod=111111111111": ["aaaaaaaaaaaa", "bbbbbbbbbbbb"], "pod=222222222222": "inspect-member"
    }),
    &["inspect-member"], 2, &[
        "rm -f --volumes -t 0 aaaaaaaaaaaa bbbbbbbbbbbb",
        "pod rm -f -t 0 111111111111 222222222222"
    ]
)]
#[case::first_member(
    LifecycleKind::Warm, 2,
    json!({
        "pods": ["111111111111", "222222222222"],
        "pod=111111111111": "inspect-member", "pod=222222222222": ["cccccccccccc"]
    }),
    &["inspect-member"], 2, &[
        "rm -f --volumes -t 0 cccccccccccc", "pod rm -f -t 0 111111111111 222222222222"
    ]
)]
#[case::both_lists(
    LifecycleKind::Cold, 1,
    json!({"containers": "inspect-containers", "pods": "inspect-pods"}),
    &["inspect-containers", "inspect-pods"], 0, &[]
)]
#[case::partial_list_overlaps_pod_members(
    LifecycleKind::Cold, 1,
    json!({
        "containers": {"stdout": "123456abcdef\n", "stderr": "list interrupted"},
        "container inspect 123456abcdef": [{"Id": CONTAINER, "Pod": POD, "Config": {"Labels": null}}],
        "pods": [POD],
        (format!("pod={POD}")): [CONTAINER, "123456abcdef"]
    }),
    &["list interrupted", "19"], 1,
    &[
        "rm -f --volumes -t 0 123456abcdef0000000000000000000000000000000000000000000000000000",
        "pod rm -f -t 0 1111111111110000000000000000000000000000000000000000000000000000"
    ]
)]
#[case::foreign_member_protects_only_its_own_pod(
    LifecycleKind::Warm, 2,
    json!({
        "containers": ["aaaaaaaaaaaa"],
        "pods": [POD, "222222222222"],
        (format!("pod={POD}")): {"stdout": format!("{CONTAINER}\n"), "stderr": "members-partial"},
        "pod=222222222222": ["cccccccccccc"],
        (format!("container inspect {CONTAINER}")): [{
            "Id": CONTAINER, "Pod": POD, "Config": {"Labels": {"goodfetch.bench.run": "other-run"}}
        }]
    }),
    &["members-partial", "conflict", "skipped pod"], 2,
    &["rm -f --volumes -t 0 aaaaaaaaaaaa cccccccccccc", "pod rm -f -t 0 222222222222"]
)]
#[case::unlabelled_short_peer_in_the_second_pod(
    LifecycleKind::Cold, 1, interrupted_peer_listings("123456abcdef"),
    &["first interrupted", "second interrupted", "conflict", "skipped pod 111111111111"],
    2, SECOND_POD_REMOVED
)]
#[case::unlabelled_full_peer_inspected_after_the_foreign_member(
    LifecycleKind::Cold, 1, interrupted_peer_listings(SAME_PREFIX),
    &["first interrupted", "second interrupted", "conflict", "skipped pod 111111111111"],
    2, SECOND_POD_REMOVED
)]
#[case::unconfirmed_sibling_beside_a_resolved_short_peer(
    LifecycleKind::Warm,
    2,
    unconfirmed_sibling(),
    SIBLING_DIAGNOSTICS,
    2,
    OWNED_PEER_REMOVED
)]
#[case::unconfirmed_member_leaves_an_unrelated_pod_eligible(
    LifecycleKind::Cold, 1, interrupted_member(&["aaaaaaaaaaaa"], "bbbbbbbbbbbb"),
    &["members interrupted", "lookup unavailable"], 2,
    &["rm -f --volumes -t 0 aaaaaaaaaaaa", "pod rm -f -t 0 222222222222"]
)]
fn partial_inspection_stops_dispatch_and_removes_known_members(
    #[case] first: LifecycleKind,
    #[case] jobs: u32,
    #[case] responses: Value,
    #[case] diagnostics: &[&str],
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

    let report = validate_service(&env);

    let [cell] = report.scenarios.as_slice() else {
        panic!("expected dispatch to stop after the first lifecycle: {report:?}");
    };
    assert!(!report.passed);
    assert_eq!(cell.lifecycle, first);
    assert_eq!(cell.jobs_checked, jobs);
    assert_eq!(cell.surviving_children, survivors);
    let detail = cell.teardown_error.as_ref().unwrap();
    assert!(!detail.contains("other-run"));
    for diagnostic in diagnostics {
        assert!(detail.contains(diagnostic), "{detail}");
    }
    assert!(detail.contains("goodfetch.bench.run="), "{detail}");
    assert!(cell.violations.contains(detail));
    assert_eq!(report.violations, std::slice::from_ref(detail));
    assert_removals(&bin, removals);
}

fn assert_removals(bin: &Path, removals: &[&str]) {
    let log = fs::read_to_string(bin.join("podman.log")).unwrap();
    let commands = log
        .lines()
        .filter(|line| line.contains("rm "))
        .collect::<Vec<_>>();
    assert_eq!(commands, removals, "{log}");
}

#[derive(Clone, Copy, Debug)]
enum Scan {
    Unlabelled,
    Unavailable,
    Clean,
    One,
    Two,
    Partial,
    UnconfirmedSibling,
}

fn labelled_service(
    dir: &Path,
    python: &Path,
    bin: &Path,
    first: LifecycleKind,
    reported: u32,
    job: u32,
    scan: Scan,
) {
    install_driver(
        dir,
        python,
        first,
        &reported.to_string(),
        job,
        include_bytes!("../../../fixtures/labelled_service.py"),
    );
    let responses = match scan {
        Scan::Unlabelled => return,
        Scan::Unavailable => None,
        Scan::Clean => Some(json!({})),
        Scan::One => Some(json!({"containers": ["aaaaaaaaaaaa"]})),
        Scan::Two => Some(json!({"containers": ["aaaaaaaaaaaa", "bbbbbbbbbbbb"]})),
        Scan::Partial => {
            Some(json!({"containers": ["aaaaaaaaaaaa", "bbbbbbbbbbbb"], "pods": "inspect-pods"}))
        }
        Scan::UnconfirmedSibling => Some(unconfirmed_sibling()),
    };
    service_with_responses(dir, bin, first, responses);
}

fn validation_env(first: LifecycleKind, reported: u32, scan: Scan) -> TestEnv {
    let env = TestEnv::new();
    let bin = env.folder().join("bin");
    let env = env.with_variable("PATH", bin.to_str().unwrap());
    let dir = env.folder();
    let python = resolve_executable_on_path("python3").unwrap();
    labelled_service(dir, &python, &bin, first, reported, 1, scan);
    env
}

#[test]
fn clean_service_allows_both_lifecycles() {
    let env = validation_env(LifecycleKind::Cold, 0, Scan::Clean);

    let report = validate_service(&env);

    assert!(report.passed, "{report:?}");
    assert_eq!(report.scenarios.len(), 2);
    let starts = fs::read_to_string(env.folder().join("starts")).unwrap();
    let jobs = fs::read_to_string(env.folder().join("jobs")).unwrap();
    assert_eq!(starts, "cold\nwarm\n");
    assert_eq!(jobs, "cold\nwarm\nwarm\n");
    for cell in report.scenarios {
        assert_eq!(cell.surviving_children, 0);
        assert!(cell.teardown_error.is_none());
    }
}

#[rstest]
#[case::cold_same(LifecycleKind::Cold, 1, Scan::One, 1)]
#[case::warm_same(LifecycleKind::Warm, 1, Scan::One, 1)]
#[case::guard_found_more(LifecycleKind::Cold, 1, Scan::Two, 2)]
#[case::driver_found_more(LifecycleKind::Warm, 2, Scan::One, 2)]
#[case::later_clean(LifecycleKind::Cold, 1, Scan::Clean, 1)]
#[case::later_failed(LifecycleKind::Warm, 1, Scan::Unavailable, 1)]
#[case::partial_scan(LifecycleKind::Cold, 1, Scan::Partial, 2)]
#[case::no_label(LifecycleKind::Warm, 1, Scan::Unlabelled, 1)]
fn validation_counts_each_service_once(
    #[case] first: LifecycleKind,
    #[case] reported: u32,
    #[case] scan: Scan,
    #[case] survivors: u32,
) {
    let env = validation_env(first, reported, scan);

    let report = validate_service(&env);

    let [cell] = report.scenarios.as_slice() else {
        panic!("expected one attempted lifecycle: {report:?}");
    };
    assert!(!report.passed);
    assert_eq!(cell.lifecycle, first);
    assert_eq!(cell.jobs_checked, 1);
    assert_eq!(cell.jobs[0].adapter_reported_success, Some(true));
    assert_eq!(cell.jobs[0].traffic.as_ref().unwrap().case_requests, 8);
    assert_eq!(cell.surviving_children, survivors);
    let detail = cell.teardown_error.as_ref().unwrap();
    assert!(detail.contains("reported by the driver"), "{detail}");
    if matches!(scan, Scan::Partial) {
        assert!(detail.contains("inspect-pods"), "{detail}");
    }
    assert_dispatches(env.folder(), first, 1);
}

fn assert_dispatches(dir: &Path, lifecycle: LifecycleKind, attempts: usize) {
    let starts = fs::read_to_string(dir.join("starts")).unwrap();
    assert_eq!(starts.trim(), lifecycle.label());
    let jobs = fs::read_to_string(dir.join("jobs")).unwrap();
    assert_eq!(jobs.lines().count(), attempts);
    assert!(jobs.lines().all(|job| job == lifecycle.label()));
}

#[rstest]
#[case::cold_same(LifecycleKind::Cold, 1, Scan::One, 0, 1, 1)]
#[case::warm_same(LifecycleKind::Warm, 1, Scan::One, 0, 1, 1)]
#[case::guard_found_more(LifecycleKind::Warm, 1, Scan::Two, 0, 1, 2)]
#[case::driver_found_more(LifecycleKind::Cold, 2, Scan::One, 0, 1, 2)]
#[case::later_clean(LifecycleKind::Warm, 1, Scan::Clean, 0, 1, 1)]
#[case::later_failed(LifecycleKind::Cold, 1, Scan::Unavailable, 0, 1, 1)]
#[case::partial_scan(LifecycleKind::Warm, 1, Scan::Partial, 0, 1, 2)]
#[case::no_label(LifecycleKind::Cold, 1, Scan::Unlabelled, 0, 1, 1)]
#[case::warm_final_scan(LifecycleKind::Warm, 0, Scan::Partial, 0, 2, 2)]
#[case::after_warmup(LifecycleKind::Warm, 2, Scan::One, 1, 1, 2)]
#[case::warm_no_label(LifecycleKind::Warm, 1, Scan::Unlabelled, 0, 1, 1)]
#[case::unconfirmed_sibling(LifecycleKind::Cold, 0, Scan::UnconfirmedSibling, 0, 1, 2)]
fn partial_ledger_counts_each_service_once(
    #[case] lifecycle: LifecycleKind,
    #[case] reported: u32,
    #[case] scan: Scan,
    #[case] warmups: u32,
    #[case] measured: usize,
    #[case] survivors: u32,
) {
    python_controller(|| {
        let tmp = std::env::current_dir().unwrap();
        let dir = tmp.join("registry/shutdown");
        let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
        labelled_service(
            &dir,
            &python,
            &tmp.join("bin"),
            lifecycle,
            reported,
            warmups + 1,
            scan,
        );

        let result = run_shutdown_campaign(&tmp, lifecycle, warmups);

        let Err(MicroError::WorkerFailed { detail, .. }) = result else {
            panic!("expected shutdown failure, got {result:?}");
        };
        assert_dispatches(
            &dir,
            lifecycle,
            measured + usize::try_from(warmups).unwrap(),
        );
        let rows = retained(&tmp.join("trial.ndjson"));
        assert_eq!(rows.len(), measured);
        if matches!(scan, Scan::UnconfirmedSibling) {
            assert_removals(&tmp.join("bin"), OWNED_PEER_REMOVED);
        }
        for row in rows {
            assert_eq!(row.surviving_children, survivors);
            assert_eq!(row.verified_results, 0);
            assert!(!row.oracle_ok && !row.same_work_ok);
            assert!(
                row.delivery_timing
                    .is_none_or(|timing| timing.steady_rate_per_sec.is_none())
            );
            assert!(row.usage.wall_seconds > 0.0);
            let workload = row.provenance.unwrap().workload.unwrap();
            assert_eq!(workload.adapter_reported_success, Some(true));
            assert_eq!(workload.traffic.unwrap().case_requests, 8);
            let reason = row.failed_reason.unwrap();
            if reported > 0 {
                assert!(reason.contains("reported by the driver"), "{reason}");
            }
            if matches!(scan, Scan::Partial) {
                assert!(reason.contains("inspect-pods"), "{reason}");
                assert!(detail.contains("inspect-pods"), "{detail}");
            }
            if matches!(scan, Scan::UnconfirmedSibling) {
                for diagnostic in SIBLING_DIAGNOSTICS {
                    assert!(reason.contains(diagnostic), "{reason}");
                    assert!(detail.contains(diagnostic), "{detail}");
                }
            }
        }
    });
}
