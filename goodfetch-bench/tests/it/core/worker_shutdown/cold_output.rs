//! Exercise the public cold controller, including the driver's exit and scratch lifetime.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use goodfetch_bench::adapter::{AdapterError, AdapterTrialOutput, run_cold_trial};
use goodfetch_bench::competitor::{
    CompileAxis, GuaranteeAxis, default_registry_dir, default_workspace_root, load_competitor_dir,
};
use goodfetch_bench::session::native_backend;
use goodfetch_bench::{PageCacheMode, RunTermination};
use goodfetch_test_support::TestEnv;

use crate::common::driver::{PYTHON, python_controller};
use crate::common::engine_script::{ARTICLE, handled, scripted_driver};

fn assert_delivery(output: &AdapterTrialOutput) {
    assert_eq!(output.pages_fetched, 1);
    assert_eq!(output.handler_calls, Some(1));
    assert_eq!(output.items.len(), 1);
    assert_eq!(output.items[0].url, ARTICLE);
    assert!(output.delivery_timing.is_some());
    assert_eq!(
        output
            .http_client
            .as_ref()
            .unwrap()
            .settings
            .request_timeout_ms,
        Some(41_500)
    );
}

#[rstest::rstest]
#[case::clean(0, None)]
#[case::failed(17, Some("late-failure"))]
fn a_handled_delivery_reaches_the_controller_before_consumer_exit(
    #[case] exit_code: u8,
    #[case] failure: Option<&str>,
) {
    python_controller(|| {
        // The controller runs with a private PATH.
        let bin = std::env::var_os("PATH").unwrap();
        symlink(
            std::env::var_os(PYTHON).unwrap(),
            Path::new(&bin).join("python3"),
        )
        .unwrap();
        let env = TestEnv::new();
        let root = env.folder();
        let (_, spec) = scripted_driver(&env, "handled", ARTICLE, &[handled()], exit_code);
        fs::File::create_new(root.join("observe-delivery")).unwrap();
        let workspace = default_workspace_root();
        let mut driver = load_competitor_dir(
            &default_registry_dir(&workspace).join("foxhound"),
            &workspace,
        )
        .unwrap();
        driver.manifest.run_cmd.default[0] = crate::bench_bin().to_str().unwrap().to_owned();
        let mut profile = driver
            .manifest
            .profiles
            .get(CompileAxis::Base, GuaranteeAxis::Matched)
            .unwrap()
            .clone();
        profile
            .env
            .insert("PATH".into(), root.to_str().unwrap().into());
        profile.env.insert(
            "GOODFETCH_BENCH_HANDLED_SCRIPT".into(),
            root.join("engine").to_str().unwrap().into(),
        );

        let result = run_cold_trial(
            native_backend().as_ref(),
            &driver,
            &profile,
            &spec,
            PageCacheMode::Unchanged,
            &[],
        );

        let received = fs::read(root.join("observed.json")).unwrap_or_else(|_| {
            panic!("worker could not observe its delivery before exit: {result:?}")
        });
        let delivered: AdapterTrialOutput = serde_json::from_slice(&received).unwrap();
        assert_delivery(&delivered);
        assert!(delivered.ok);
        assert!(delivered.teardown_error.is_none());
        assert!(!root.join("escaped").exists());
        let execution = if let Some(reason) = failure {
            let AdapterError::Teardown { execution, source } = result.unwrap_err() else {
                panic!("expected failed shutdown");
            };
            let AdapterError::Shutdown {
                surviving_children,
                detail,
            } = *source
            else {
                panic!("missing shutdown source");
            };
            assert_eq!(surviving_children, 0);
            assert!(detail.contains(reason), "{detail}");
            *execution
        } else {
            result.unwrap()
        };
        assert_eq!(
            execution.termination,
            RunTermination::Exited { code: Some(0) }
        );
        assert_eq!(execution.surviving_children, 0);
        assert!(execution.usage.processes_observed > 0);
        let output = execution.output.unwrap();
        assert_delivery(&output);
        assert_eq!(output.ok, failure.is_none());
        assert_eq!(output.teardown_error.is_some(), failure.is_some());
    });
}
