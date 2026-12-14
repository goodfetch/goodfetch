//! The process Plugin target (#171, Seam 3) against two toy Plugins of the
//! `sample_store` kind, each a real process speaking the plugin protocol
//! over its stdio: `goodfetch-toy-plugin`, which conforms, and the same
//! executable with `--forget`, which keeps no value and so is broken in the
//! `replace` capability it declares. With `--leave-out`, it declares one
//! capability fewer, which the suite then never reaches.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use goodfetch_conformance::{
    PluginSuite, PluginSuiteError, PluginTarget, ProvingGround, run_plugin_suite,
};
use goodfetch_protocol::journey::FeatureId;
use goodfetch_protocol::plugin::{HelloRefusal, ManifestField, PluginManifest};
use goodfetch_protocol::result_document::{
    CapabilityResult, CaseOutcome, ConformanceDocument, LoadedDocument, Outcome, ResultDocument,
    TargetIdentity, read,
};
use goodfetch_test_support::{ProvingGround as LocalCopy, TestEnv};
use serde_json::{Value, json};

use crate::schema_violations;

/// This commit's toy Plugin.
const TOY_PLUGIN: &str = env!("CARGO_BIN_EXE_goodfetch-toy-plugin");

/// The toy Plugin's manifest as approved: a `sample_store` at
/// `network_level`, speaking plugin protocol 0.1.
fn approved(network_level: &str) -> PluginManifest {
    PluginManifest::read(
        json!({
            "manifest_version": "0.1",
            "name": "goodfetch-toy-plugin",
            "version": env!("CARGO_PKG_VERSION"),
            "kinds": ["sample_store"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "goodfetch-toy-plugin",
            "network_level": network_level,
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap()
}

/// The toy Plugin started with `arguments`, in the test's folder, with
/// nothing in its environment the harness does not add, and held to its
/// manifest approved at network level `none`.
fn toy(env: &TestEnv, arguments: &[&str]) -> PluginTarget {
    PluginTarget {
        manifest: approved("none"),
        executable: TOY_PLUGIN.into(),
        arguments: arguments
            .iter()
            .map(|&argument| argument.to_owned())
            .collect(),
        environment: BTreeMap::new(),
        folder: env.folder().to_path_buf(),
    }
}

/// The `sample_store` suite run against `target`, the toy Plugin in
/// `env`, and the local copy of the Proving ground.
fn run_against(
    env: &TestEnv,
    target: &PluginTarget,
) -> Result<ConformanceDocument, PluginSuiteError> {
    let copy = LocalCopy::start(env, env.seed()).unwrap();
    let proving_ground = ProvingGround::local(&copy.address().to_string());
    run_plugin_suite(&PluginSuite::sample_store(), target, &proving_ground)
}

/// The `sample_store` suite run against the toy Plugin started with
/// `arguments`, and the local copy of the Proving ground.
fn run(arguments: &[&str]) -> ConformanceDocument {
    let env = TestEnv::new();
    run_against(&env, &toy(&env, arguments)).unwrap()
}

/// Why the `sample_store` suite refused the toy Plugin started with
/// `arguments` and held to `manifest`, before any case.
fn refused(arguments: &[&str], manifest: PluginManifest) -> PluginSuiteError {
    let env = TestEnv::new();
    let target = PluginTarget {
        manifest,
        ..toy(&env, arguments)
    };
    run_against(&env, &target).unwrap_err()
}

/// Covers: `story:7-77`, `story:7-100`
#[test]
fn a_hello_claiming_a_kind_the_manifest_did_not_approve_is_refused_with_plugin_manifest_mismatch() {
    let refused = refused(&["--claim-kind", "hook"], approved("none"));

    assert!(
        matches!(
            &refused,
            PluginSuiteError::HelloNotAccepted(refusal @ HelloRefusal::ManifestMismatch {
                field: ManifestField::Kinds
            }) if refusal.code().as_str() == "plugin_manifest_mismatch"
        ),
        "{refused:?}"
    );
}

/// Covers: `story:7-77`, `story:7-100`
#[test]
fn a_hello_at_another_network_level_than_approved_is_refused_with_plugin_manifest_mismatch() {
    let refused = refused(&[], approved("proxy_tcp"));

    assert!(
        matches!(
            &refused,
            PluginSuiteError::HelloNotAccepted(HelloRefusal::ManifestMismatch {
                field: ManifestField::NetworkLevel
            })
        ),
        "{refused:?}"
    );
}

/// A Plugin that shares no plugin protocol version with the harness says
/// so in its reply to `hello`, which is its first message (ADR 0066).
///
/// Covers: `story:7-77`, `story:7-100`
#[test]
fn a_plugin_that_shares_no_protocol_version_answers_hello_with_plugin_protocol_unsupported_first() {
    let refused = refused(&["--protocol", "9.0", "9.1"], approved("none"));

    assert!(
        matches!(
            &refused,
            PluginSuiteError::HelloRefused { error }
                if error["data"]["code"] == "plugin_protocol_unsupported"
                    && error["data"]["retryable"] == false
        ),
        "{refused:?}"
    );
}

/// Covers: `story:7-77`
#[test]
fn a_plugin_that_speaks_before_its_answer_to_hello_is_refused() {
    let refused = refused(&["--speak-first"], approved("none"));

    assert!(
        matches!(
            &refused,
            PluginSuiteError::HelloNotFirst { first } if first["method"] == "$/log"
        ),
        "{refused:?}"
    );
}

/// Each capability's name and outcome.
fn outcomes(document: &ConformanceDocument) -> Vec<(&str, Outcome)> {
    document
        .capabilities()
        .iter()
        .map(|capability| (capability.name(), capability.outcome()))
        .collect()
}

/// The outcome of each case, in the suite's order.
fn case_outcomes(document: &ConformanceDocument) -> Vec<(&str, CaseOutcome)> {
    document
        .capabilities()
        .iter()
        .flat_map(CapabilityResult::cases)
        .map(|case| (case.facts().id.as_str(), case.outcome()))
        .collect()
}

/// Covers: `story:2-51`, `plugin-kind:sample_store`
#[test]
fn the_conforming_toy_plugin_is_proved_in_every_capability_in_a_valid_conformance_document() {
    let document = run(&[]);
    crate::keep(&document, "sample-store-toy-plugin");

    let header = document.header();
    let written = ResultDocument::Conformance(document.clone());
    let covers: Vec<Vec<&str>> = document
        .capabilities()
        .iter()
        .flat_map(CapabilityResult::cases)
        .map(|case| case.facts().covers.iter().map(FeatureId::as_str).collect())
        .collect();
    assert_eq!(
        (
            outcomes(&document),
            header.suite.name.as_str(),
            header.target.name.as_str(),
            &header.target.identity,
            header.target.product,
            serde_json::to_value(&written).unwrap()["kind"].clone(),
            covers,
            schema_violations(&written),
        ),
        (
            vec![
                ("put", Outcome::Proved),
                ("replace", Outcome::Proved),
                ("newer_params", Outcome::Proved),
            ],
            "sample-store",
            "goodfetch-toy-plugin",
            &TargetIdentity::Version(env!("CARGO_PKG_VERSION").to_owned()),
            None,
            json!("conformance"),
            vec![vec!["story:2-51"]; 3],
            Vec::<String>::new(),
        )
    );
    assert_eq!(
        read(&serde_json::to_vec(&written).unwrap()).unwrap(),
        LoadedDocument::Conformance(document)
    );
}

/// Covers: `story:2-51`
#[test]
fn a_toy_plugin_broken_in_a_declared_capability_fails_it_with_its_case_and_evidence() {
    let document = run(&["--forget"]);

    let failed = &document.capabilities()[1].cases()[0];
    let entry = &failed.facts().entries[0];
    let answers: Vec<&Value> = entry
        .evidence
        .messages
        .iter()
        .filter(|kept| kept["from"] == "plugin")
        .map(|kept| &kept["message"]["result"])
        .collect();
    assert_eq!(
        (
            outcomes(&document),
            case_outcomes(&document),
            entry
                .checks
                .iter()
                .map(|check| (check.name.as_str(), check.passed))
                .collect::<Vec<_>>(),
            answers,
        ),
        (
            vec![
                ("put", Outcome::Proved),
                ("replace", Outcome::Failed),
                ("newer_params", Outcome::Proved),
            ],
            vec![
                (
                    "a-value-under-a-new-key-replaces-nothing",
                    CaseOutcome::Passed
                ),
                ("a-value-under-a-kept-key-replaces-it", CaseOutcome::Failed),
                (
                    "params-from-a-newer-engine-are-read-without-their-unknown-field",
                    CaseOutcome::Passed
                ),
            ],
            vec![
                ("the first value under the key replaces nothing", true),
                ("the second value under the key replaces the first", false),
            ],
            vec![&json!({ "replaced": false }), &json!({ "replaced": false })],
        )
    );
    assert_eq!(
        schema_violations(&ResultDocument::Conformance(document)),
        Vec::<String>::new()
    );
}

/// Covers: `story:2-51`
#[test]
fn a_capability_the_toy_plugin_does_not_declare_is_never_reached_and_stays_unproved() {
    let document = run(&["--leave-out", "newer_params"]);

    let unreached = &document.capabilities()[2].cases()[0];
    assert_eq!(
        (
            outcomes(&document),
            unreached.outcome(),
            unreached.facts().entries.len(),
        ),
        (
            vec![
                ("put", Outcome::Proved),
                ("replace", Outcome::Proved),
                ("newer_params", Outcome::Unproved),
            ],
            CaseOutcome::NotReached,
            0,
        )
    );
}

/// The harness gives the Plugin the plugin protocol's cookie, without which
/// the toy Plugin, started by hand, refuses to run (ADR 0033).
///
/// Covers: `story:2-51`
#[test]
fn the_toy_plugin_started_without_the_cookie_refuses_to_run() {
    let started = Command::new(TOY_PLUGIN)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(
        (started.status.success(), started.stdout.is_empty()),
        (false, true)
    );
}

/// Covers: `story:2-51`
#[test]
fn a_plugin_that_declares_no_implementation_of_the_suites_kind_is_refused() {
    let env = TestEnv::new();
    let copy = LocalCopy::start(&env, env.seed()).unwrap();
    let proving_ground = ProvingGround::local(&copy.address().to_string());
    let refused =
        run_plugin_suite(&PluginSuite::extract(), &toy(&env, &[]), &proving_ground).unwrap_err();

    assert!(
        matches!(
            &refused,
            PluginSuiteError::KindUndeclared { kind, declared }
                if kind == "extract" && declared == &["sample_store".to_owned()]
        ),
        "{refused:?}"
    );
}

/// `plugin test` in Collie's built executable gives the same conformance
/// result documents as `goodfetch-conformance` for #171's conforming and
/// broken (`--forget`) toy Plugins (ADRs 0033 and 0094; issue 212).
///
/// Covers: `story:2-51`, `story:2-77`, `command:plugin.test`
#[rstest::rstest]
#[case::conforming(&[])]
#[case::broken(&["--forget"])]
#[case::all_three_states(&["--forget", "--leave-out", "newer_params"])]
fn collie_plugin_test_matches_harness_for_conforming_and_broken_toy_plugins(
    #[case] toy_args: &[&str],
) {
    let env = TestEnv::new();
    let seed = env.seed();

    // 1. Run directly through `goodfetch-conformance`'s harness.
    let copy = LocalCopy::start(&env, seed).unwrap();
    let proving_ground = ProvingGround::local(&copy.address().to_string());
    let harness_doc = run_plugin_suite(
        &PluginSuite::sample_store(),
        &toy(&env, toy_args),
        &proving_ground,
    )
    .unwrap();
    drop(copy);

    // 2. Run through Collie's built executable (`goodfetch-collie plugin test`)
    //    using the same seed supplied through `GOODFETCH_BROWSERS_PATH`.
    let cache = env.folder().join("prepared-browsers");
    let pg_binary = goodfetch_test_support::tools()
        .unwrap()
        .path(goodfetch_test_support::Tool::ProvingGround)
        .unwrap()
        .to_owned();
    goodfetch_test_support::lay_out_proving_ground_entry(
        &cache,
        &pg_binary,
        env!("CARGO_PKG_VERSION"),
        seed,
    );
    let bundle = env.folder().join("toy-bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    let toy_dest = bundle.join("goodfetch-toy-plugin");
    if std::fs::hard_link(TOY_PLUGIN, &toy_dest).is_err() {
        std::fs::copy(TOY_PLUGIN, &toy_dest).unwrap();
    }
    let manifest = json!({
        "manifest_version": "0.1",
        "name": "goodfetch-toy-plugin",
        "version": env!("CARGO_PKG_VERSION"),
        "kinds": ["sample_store"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "goodfetch-toy-plugin",
        "network_level": "none",
    });
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();

    let collie = goodfetch_test_support::tools()
        .unwrap()
        .path(goodfetch_test_support::Tool::Collie)
        .unwrap()
        .to_owned();
    let mut cmd_args = vec![
        "plugin".to_owned(),
        "test".to_owned(),
        bundle.to_str().unwrap().to_owned(),
        "--json".to_owned(),
    ];
    if !toy_args.is_empty() {
        cmd_args.push("--".to_owned());
        cmd_args.extend(toy_args.iter().map(|arg| (*arg).to_owned()));
    }
    let output = goodfetch_test_support::cli(&env, &collie)
        .args(&cmd_args)
        .env(goodfetch_test_support::BROWSERS_PATH_VARIABLE, &cache)
        .run()
        .unwrap();
    assert_eq!(output.exit, Some(0), "collie plugin test failed:\n{output}");

    let LoadedDocument::Conformance(cli_doc) = read(output.stdout.as_bytes()).unwrap() else {
        panic!("expected conformance document from CLI: {}", output.stdout);
    };
    assert_eq!(cli_doc, harness_doc);
}
