//! Native HTTP settings reported by the Foxhound competitive adapter.

use std::collections::BTreeMap;

use goodfetch_bench::adapter::AdapterTrialSpec;
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis};
use goodfetch_bench::first_party::{FoxhoundWarmRunner, run_foxhound_competitor_cli};
use goodfetch_bench::proving_ground::ProvingGroundHandle;
use goodfetch_bench::schema::MicroError;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

fn foxhound_http_spec() -> AdapterTrialSpec {
    AdapterTrialSpec {
        scenario: "raw".to_owned(),
        seed_url: "http://realistic.localhost:8080/sites/1/1".to_owned(),
        proving_ground_addr: "127.0.0.1:8080".to_owned(),
        expected_pages: 1,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        timeout_ms: 10_000,
        extra: BTreeMap::new(),
    }
}

fn cold_trial(env: &TestEnv, spec: &AdapterTrialSpec) -> Value {
    let input = env.folder().join("spec.json");
    let output = env.folder().join("result.json");
    std::fs::write(&input, serde_json::to_vec(spec).expect("spec")).expect("write spec");

    run_foxhound_competitor_cli(Some(&input), Some(&output), false).expect("cold job");

    serde_json::from_slice(&std::fs::read(output).expect("result")).expect("trial output")
}

fn nonexecutable_engine(env: &TestEnv) -> AdapterTrialSpec {
    // A regular file passes shipped binary preparation but cannot start an engine.
    let binary = env.folder().join("foxhound.exe");
    std::fs::write(&binary, b"not an executable").expect("create nonexecutable file");
    AdapterTrialSpec {
        concurrency: 4,
        extra: [("shipped_bin".to_owned(), json!(binary))].into(),
        ..foxhound_http_spec()
    }
}

#[test]
fn foxhound_http_failed_engine_launch_interrupts_the_warm_session() {
    let env = TestEnv::new();
    let spec = nonexecutable_engine(&env);

    let result = FoxhoundWarmRunner::new().run_trial(&spec);

    assert!(matches!(result, Err(MicroError::Io { .. })));
}

#[rstest::rstest]
#[case::matched(GuaranteeAxis::Matched, "base-matched")]
#[case::default(GuaranteeAxis::Default, "base-default")]
fn foxhound_http_failed_engine_launch_leaves_controls_unknown(
    #[case] guarantee_axis: GuaranteeAxis,
    #[case] profile: &str,
) {
    let env = TestEnv::new();
    let spec = AdapterTrialSpec {
        guarantee_axis,
        profile_name: profile.to_owned(),
        ..nonexecutable_engine(&env)
    };

    let failed = cold_trial(&env, &spec);

    assert_unconfigured_failure(&failed);
}

#[test]
fn foxhound_http_failure_reports_applied_controls_on_a_reused_engine() {
    let pg = ProvingGroundHandle::start(4144, None).expect("start proving ground");
    let mut spec = AdapterTrialSpec {
        seed_url: format!(
            "http://realistic.localhost:{}/sites/1/1",
            pg.address().port()
        ),
        proving_ground_addr: pg.address().to_string(),
        ..foxhound_http_spec()
    };
    let mut runner = FoxhoundWarmRunner::new();
    let first = runner.run_trial(&spec).expect("completed job");
    // A non-HTTP seed fails locally after the next job's configuration.
    spec.seed_url = "ftp://realistic.localhost/sites/1/1".to_owned();
    spec.concurrency = 4;
    spec.guarantee_axis = GuaranteeAxis::Default;
    spec.profile_name = "base-default".to_owned();
    let second = runner.run_trial(&spec).expect("reused engine");

    assert!(first.ok, "{:?}", first.error);
    assert!(!second.ok);
    let first = serde_json::to_value(first).expect("first trial");
    let second = serde_json::to_value(second).expect("second trial");
    assert_eq!(
        first["http_client"],
        json!({
            "page_attempts": null,
            "budget_rejections": null,
            "settings": {
                "worker_limit": 1,
                "page_budget": null,
                "request_timeout_ms": 10_000,
                "retry_limit": 0,
                "transport_retry_limit": null,
                "client_scope": "job",
                "policy_scope": "disabled",
                "document_cache": "bypassed"
            }
        })
    );
    assert_eq!(
        second["http_client"],
        json!({
            "page_attempts": null,
            "budget_rejections": null,
            "settings": {
                "worker_limit": 4,
                "page_budget": null,
                "request_timeout_ms": 30_000,
                "retry_limit": 2,
                "transport_retry_limit": null,
                "client_scope": "job",
                "policy_scope": "shared",
                "document_cache": "bypassed"
            }
        })
    );
}

#[test]
fn foxhound_http_preparation_failure_never_claims_unapplied_controls() {
    let spec = AdapterTrialSpec {
        scenario: "handled".to_owned(),
        proving_ground_addr: "invalid".to_owned(),
        ..foxhound_http_spec()
    };
    let failed = FoxhoundWarmRunner::new()
        .run_trial(&spec)
        .expect("job error");

    assert_unconfigured_failure(&serde_json::to_value(failed).expect("failed job"));
}

fn assert_unconfigured_failure(failed: &Value) {
    assert_eq!(failed["ok"], false, "{failed}");
    assert!(failed["error"].is_string());
    assert_eq!(failed["pages_fetched"], 0);
    assert_eq!(failed["items"], json!([]));
    assert_eq!(failed["browser_launched"], false);
    assert_eq!(
        failed["http_client"],
        json!({
            "page_attempts": null,
            "budget_rejections": null,
            "settings": {
                "worker_limit": null,
                "page_budget": null,
                "request_timeout_ms": null,
                "retry_limit": null,
                "transport_retry_limit": null,
                "client_scope": null,
                "policy_scope": null,
                "document_cache": null
            }
        })
    );
}

#[test]
fn foxhound_http_cold_extraction_discloses_controls_separately_from_deliveries() {
    let pg = ProvingGroundHandle::start(4144, None).expect("start proving ground");
    let spec = AdapterTrialSpec {
        scenario: "extraction".to_owned(),
        seed_url: format!("http://article.localhost:{}/sites/1/1", pg.address().port()),
        proving_ground_addr: pg.address().to_string(),
        extract_main_content: true,
        concurrency: 4,
        timeout_ms: 41_500,
        ..foxhound_http_spec()
    };
    let env = TestEnv::new();

    let trial = cold_trial(&env, &spec);

    assert_eq!(trial["ok"], true, "{trial}");
    assert_eq!(trial["pages_fetched"], 1);
    assert_eq!(trial["http_client"]["settings"]["worker_limit"], 4);
    assert_eq!(
        trial["http_client"]["settings"]["request_timeout_ms"],
        41_500
    );
    assert_eq!(trial["http_client"]["settings"]["page_budget"], Value::Null);
    assert_eq!(trial["http_client"]["page_attempts"], Value::Null);
}
