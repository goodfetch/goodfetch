//! Rust SDK projection tests for `run.compare_quality` (spec #4752, issue #4849):
//! verifies async `Foxhound::compare_quality` and sync `blocking::Foxhound::compare_quality`
//! disabled zero-read path, parameter refusal, missing-run refusal, and closed-connection error.

use goodfetch_foxhound::{
    ErrorCode, Foxhound, QualityPopulation, QualityStatus, QualityThresholds,
    RunCompareQualityParams, RunId, blocking,
};
use goodfetch_test_support::{TestEnv, real_time_runtime};

use super::options;

fn base_params(run_id: &str) -> RunCompareQualityParams {
    RunCompareQualityParams {
        run_id: RunId::parse(run_id).unwrap(),
        history_run_ids: Vec::new(),
        dataset: None,
        fields: Vec::new(),
        window: None,
        sample_size: None,
        eligibility: None,
        thresholds: None,
        disabled: None,
    }
}

/// Covers: `operation:run.compare_quality`
#[test]
fn async_compare_quality_supports_disabled_refusals_and_closed() {
    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();

        let mut disabled_params = base_params("nonexistent-run");
        disabled_params.disabled = Some(true);
        let disabled = foxhound.compare_quality(disabled_params).await.unwrap();
        assert_eq!(disabled.status, QualityStatus::Disabled);
        assert_eq!(disabled.population, QualityPopulation::Complete);
        assert_eq!(disabled.reads_performed, 0);

        let mut bad_window = base_params("nonexistent-run");
        bad_window.window = Some(51);
        let err = foxhound.compare_quality(bad_window).await.unwrap_err();
        assert_ne!(err.code(), ErrorCode::CLOSED, "{err:?}");

        let mut bad_bps = base_params("nonexistent-run");
        bad_bps.thresholds = Some(QualityThresholds {
            min_field_coverage_bps: Some(10_001),
            ..QualityThresholds::default()
        });
        let bps_err = foxhound.compare_quality(bad_bps).await.unwrap_err();
        assert_ne!(bps_err.code(), ErrorCode::CLOSED, "{bps_err:?}");

        let missing_err = foxhound
            .compare_quality(base_params("missing-run"))
            .await
            .unwrap_err();
        assert_eq!(
            missing_err.code(),
            ErrorCode::RUN_NOT_FOUND,
            "{missing_err:?}"
        );

        foxhound.close().await.unwrap();
        let closed_err = foxhound
            .compare_quality(base_params("missing-run"))
            .await
            .unwrap_err();
        assert_eq!(closed_err.code(), ErrorCode::CLOSED, "{closed_err:?}");
    });
}

/// Covers: `operation:run.compare_quality`
#[test]
fn blocking_compare_quality_supports_disabled_and_refusals() {
    let env = TestEnv::new();
    let foxhound = blocking::Foxhound::connect(options(&env)).unwrap();

    let mut disabled_params = base_params("blocking-disabled");
    disabled_params.disabled = Some(true);
    let disabled = foxhound.compare_quality(disabled_params).unwrap();
    assert_eq!(disabled.status, QualityStatus::Disabled);
    assert_eq!(disabled.reads_performed, 0);

    let missing_err = foxhound
        .compare_quality(base_params("missing-run"))
        .unwrap_err();
    assert_eq!(
        missing_err.code(),
        ErrorCode::RUN_NOT_FOUND,
        "{missing_err:?}"
    );

    foxhound.clone().close().unwrap();
    let closed_err = foxhound
        .compare_quality(base_params("missing-run"))
        .unwrap_err();
    assert_eq!(closed_err.code(), ErrorCode::CLOSED, "{closed_err:?}");
}
