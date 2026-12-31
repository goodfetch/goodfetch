use goodfetch_engine::settings::{Effective, Layers, Policy, Values, resolve};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::page::ACTION_FORCE;
use goodfetch_protocol::settings::SettingsLayer;
use serde_json::{Value, json};

use super::actions::check_call_force;
use crate::guard::Action;

fn effective_with_policy(policy_force: bool, locked: bool) -> Effective {
    let mut policy = Policy::default();
    let Value::Object(table) = json!({ "action": { "force": policy_force } }) else {
        unreachable!();
    };
    let values = Values::read(SettingsLayer::OperatorPolicy, &table, Product::Collie)
        .expect("valid operator policy");
    if locked {
        policy.lock = values;
    } else {
        policy.settings = values;
    }
    let layers = Layers {
        operator_policy: policy,
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Collie, Product::Collie).expect("resolve");
    resolved
        .effective(&ACTION_FORCE)
        .expect("action.force effective")
        .clone()
}

#[test]
fn per_call_force_respects_operator_lock_and_model_weakening_guard() {
    let locked_false = effective_with_policy(false, true);
    let err = check_call_force(Some(&locked_false), false, Some(true), false).unwrap_err();
    assert_eq!(err.code(), "setting_locked");
    assert!(!check_call_force(Some(&locked_false), false, Some(false), false).unwrap());

    let unlocked_false = effective_with_policy(false, false);
    assert!(check_call_force(Some(&unlocked_false), false, Some(true), false).unwrap());
    let model_err = check_call_force(Some(&unlocked_false), false, Some(true), true).unwrap_err();
    assert_eq!(model_err.code(), "setting_locked");
    assert!(check_call_force(Some(&unlocked_false), true, Some(true), true).unwrap());
}

#[test]
fn focus_and_blur_do_not_support_force() {
    assert!(!Action::Focus.supports_force());
    assert!(!Action::Blur.supports_force());
    assert!(Action::ScrollIntoViewIfNeeded.supports_force());
    assert!(Action::Hover.supports_force());
}

#[test]
fn html_page_formats_validation_uses_none_content_type_for_ocr_and_rejects_pdf_only_views() {
    use goodfetch_protocol::page::{Asked, FormatsRequest};

    let ocr_req = FormatsRequest {
        ocr: Some(Asked),
        ..FormatsRequest::default()
    };
    let ocr_err = super::formats::validate_html_page_formats(&ocr_req)
        .expect_err("ocr must fail with OcrAssetsUnavailable");
    assert_eq!(ocr_err.code(), "convert_format_unsupported");
    let ocr_details = ocr_err.details().expect("details present");
    assert_eq!(ocr_details["reason"], "ocr_assets_unavailable");
    assert!(
        ocr_details.get("content_type").is_none() || ocr_details["content_type"].is_null(),
        "OcrAssetsUnavailable must use content_type: None, got {ocr_details:?}"
    );

    let layout_req = FormatsRequest {
        layout: Some(Asked),
        ..FormatsRequest::default()
    };
    let layout_err = super::formats::validate_html_page_formats(&layout_req)
        .expect_err("layout on HTML must fail with IncompatibleFormats");
    assert_eq!(layout_err.code(), "convert_format_unsupported");
    let layout_details = layout_err.details().expect("details present");
    assert_eq!(layout_details["reason"], "incompatible_formats");
}

/// `ConsentDeadline::exceeded` returns a non-retryable `deadline_exceeded`
/// carrying `waited_for: "consent_verdict"`, the governing timeout setting
/// (`limit`), elapsed milliseconds, and a pending-verdict `observed` note
/// so callers infer neither clearance nor a Wall and never resend input
/// (#4924, ADR 0048, ADR 0080).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the deadline test uses the Clock's test version (ADR 0059)"
)]
fn consent_deadline_exceeded_is_non_retryable_with_consent_verdict_details() {
    use std::time::{Duration, SystemTime};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_protocol::settings::TIMEOUT_ACTION;

    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let started = clock.now();
        let deadline = super::ConsentDeadline {
            deadline: Deadline::given(&TIMEOUT_ACTION, 4_000, SettingsLayer::Run),
            started,
            spent_before_start: Duration::ZERO,
            end: started + Duration::from_secs(4),
        };
        clock.sleep(Duration::from_secs(4)).await;
        let err = deadline.exceeded(clock);
        assert_eq!(err.code(), "deadline_exceeded");
        assert!(
            !err.retryable(),
            "unresolved consent verdict timeout must be non-retryable (#4747/#4924)"
        );
        let details = err.details().expect("deadline_exceeded details");
        assert_eq!(details["waited_for"], json!("consent_verdict"));
        assert_eq!(details["elapsed"], json!(4_000));
        assert_eq!(details["limit"]["key"], json!("timeout.action"));
        assert_eq!(details["limit"]["value"], json!(4_000));
        assert_eq!(details["limit"]["layer"], json!("run"));
        assert!(
            details["observed"].as_str().is_some_and(|s| !s.is_empty()),
            "observed must describe pending consent verdict: {details:?}"
        );
    });
}

/// `ConsentDeadline::from_navigation_deadlines` enforces Run-configured
/// `timeout.navigation` when per-call `timeout` is omitted (`None`),
/// accounts for time already `spent` in `open(...)`, enforces per-call
/// `timeout`, picks shorter `timeout.action` when it expires first, and
/// falls back to `timeout.action` when `timeout: null` (`None` deadline)
/// (#4924, ADR 0080).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the deadline test uses the Clock's test version (ADR 0059)"
)]
fn consent_deadline_navigation_enforces_run_navigation_timeout_and_action_fallback() {
    use std::time::{Duration, SystemTime};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_protocol::settings::{TIMEOUT_ACTION, TIMEOUT_NAVIGATION};

    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let action_30s = Deadline::given(&TIMEOUT_ACTION, 30_000, SettingsLayer::Default);

        // 1. Run-configured shorter `timeout.navigation` (4 s) with omitted per-call
        //    `timeout` (`None`), 500 ms already spent in `open(...)`, 1 s navigation.
        let nav_4s = Deadline::given(&TIMEOUT_NAVIGATION, 4_000, SettingsLayer::Run);
        let nav_started = clock.now();
        clock.sleep(Duration::from_secs(1)).await;
        let resolved_run_nav = super::ConsentDeadline::from_navigation_deadlines(
            &action_30s,
            Some(&nav_4s),
            nav_started,
            Duration::from_millis(500),
            clock.now(),
        );
        assert_eq!(
            resolved_run_nav.remaining(clock),
            Duration::from_millis(2_500),
            "4 s navigation timeout minus 500 ms open-wait and 1 s nav leaves 2.5 s"
        );
        clock.sleep(Duration::from_millis(2_500)).await;
        let err = resolved_run_nav.exceeded(clock);
        let details = err.details().expect("details");
        assert_eq!(details["limit"]["key"], json!("timeout.navigation"));
        assert_eq!(details["limit"]["value"], json!(4_000));
        assert_eq!(details["limit"]["layer"], json!("run"));
        assert_eq!(details["elapsed"], json!(4_000));
        assert!(!err.retryable());

        // 2. Per-call `timeout: Some(Some(2000))` enforces argument origin.
        let nav_arg = Deadline::argument(&TIMEOUT_NAVIGATION, 2_000).expect("valid");
        let arg_started = clock.now();
        let resolved_arg = super::ConsentDeadline::from_navigation_deadlines(
            &action_30s,
            Some(&nav_arg),
            arg_started,
            Duration::ZERO,
            clock.now(),
        );
        assert_eq!(resolved_arg.remaining(clock), Duration::from_secs(2));
        clock.sleep(Duration::from_secs(2)).await;
        let arg_err = resolved_arg.exceeded(clock);
        let arg_details = arg_err.details().expect("details");
        assert_eq!(arg_details["limit"]["key"], json!("timeout.navigation"));
        assert_eq!(arg_details["limit"]["value"], json!(2_000));
        assert_eq!(arg_details["limit"]["origin"], json!("argument"));

        // 3. Shorter `timeout.action` (3 s) beats longer `timeout.navigation` (30 s).
        let short_action = Deadline::given(&TIMEOUT_ACTION, 3_000, SettingsLayer::Run);
        let nav_30s = Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Default);
        let act_started = clock.now();
        let resolved_action = super::ConsentDeadline::from_navigation_deadlines(
            &short_action,
            Some(&nav_30s),
            act_started,
            Duration::ZERO,
            clock.now(),
        );
        assert_eq!(resolved_action.remaining(clock), Duration::from_secs(3));
        let act_err = resolved_action.exceeded(clock);
        let act_details = act_err.details().expect("details");
        assert_eq!(act_details["limit"]["key"], json!("timeout.action"));
        assert_eq!(act_details["limit"]["value"], json!(3_000));

        // 4. `timeout: null` (`None` navigation deadline) falls back to `timeout.action`.
        let fallback = super::ConsentDeadline::from_navigation_deadlines(
            &short_action,
            None,
            clock.now(),
            Duration::from_secs(1),
            clock.now(),
        );
        assert_eq!(fallback.remaining(clock), Duration::from_secs(3));
        let fb_err = fallback.exceeded(clock);
        let fb_details = fb_err.details().expect("details");
        assert_eq!(fb_details["limit"]["key"], json!("timeout.action"));
    });
}
