//! Fakes for a program's own unit tests and `TestEngine::reconcile` (issue 1293,
//! ADRs 0029, 0069, 0087, 0105, 0106):
//! - `Error::fake`, `Error::fake_with_details`, `FieldValues::fake` and
//!   `StoredBytes::fake` build test values with no engine behind `test-util`.
//! - `TestEngine::reconcile` answers an uncertain Effect on the test engine so
//!   restarting the Run's ID reaches `reconciled`, `performed` or `journal`;
//!   no catalog operation, CLI command, MCP tool or skill offers it.
//! - `test-util` builds test values alone and never a capability.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use goodfetch_collie::settings::{Settings, network, timeout};
use goodfetch_collie::testing::{FakeError, ReconciliationAnswer, TestEngine, TestEngineOptions};
use goodfetch_collie::{BoxError, EffectResult, Error, ErrorCode, FieldValues, RunId, StoredBytes};
use goodfetch_protocol::catalog::{ErrorGroup, Product, Reach};
use goodfetch_protocol::entries::operations_of;
use goodfetch_protocol::mcp_projection::{ProfileName, profile_tools};
use goodfetch_protocol::page::read::{UnreadField, UnreadReason};
use goodfetch_protocol::run::UncertainEffect;
use goodfetch_protocol::settings::{RunOrigin, SettingInvalidDetails, SettingLimit, SettingsLayer};
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache, real_time_runtime};
use serde_json::json;

/// The Proving ground seed for these tests.
const SEED: u64 = 1293;

/// Example retry-by-code helper a program unit-tests with no engine.
fn retry_with_fake_errors<T>(mut op: impl FnMut(usize) -> Result<T, Error>) -> Result<T, Error> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match op(attempt) {
            Ok(value) => return Ok(value),
            Err(error) if error.retryable() && attempt < 3 => {}
            Err(error) => return Err(error),
        }
    }
}

/// `Error::fake` and `Error::fake_with_details` produce instances with their
/// catalogued group, retryable flag and typed details, usable in a program's
/// retry-by-code unit test with no engine; `FieldValues::fake` and
/// `StoredBytes::fake` build `#[non_exhaustive]` result types behind `test-util`.
/// Covers: story:11-167
#[test]
fn fakes_build_errors_with_typed_details_and_non_exhaustive_results_without_an_engine() {
    let mut attempts = 0usize;
    let outcome = retry_with_fake_errors(|n| {
        attempts += 1;
        if n < 3 {
            Err(Error::fake(
                ErrorCode::NAVIGATION_FAILED,
                "transient load failure",
            ))
        } else {
            Ok(
                FieldValues::fake(json!({ "title": "Loaded" })).with_unread(vec![UnreadField {
                    field: "/subtitle".to_owned(),
                    reason: UnreadReason::NoElement,
                    text: None,
                }]),
            )
        }
    })
    .unwrap();
    assert_eq!(attempts, 3);
    assert_eq!(outcome.values, json!({ "title": "Loaded" }));
    assert_eq!(outcome.unread.len(), 1);
    assert_eq!(outcome.unread[0].field, "/subtitle");

    let mut non_retryable_attempts = 0usize;
    let setting_details = SettingInvalidDetails {
        key: "timeout.navigation".to_owned(),
        layer: Some(SettingsLayer::Run),
        reason: "must be positive".to_owned(),
        limit: Some(SettingLimit {
            key: "timeout.navigation".to_owned(),
            value: json!(0),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        }),
        fix: None,
    };
    let refused = retry_with_fake_errors::<()>(|_| {
        non_retryable_attempts += 1;
        Err(Error::fake_with_details(
            ErrorCode::SETTING_INVALID,
            "timeout.navigation must be positive",
            &setting_details,
        ))
    })
    .unwrap_err();
    assert_eq!(non_retryable_attempts, 1);
    assert_eq!(refused.code(), ErrorCode::SETTING_INVALID);
    assert_eq!(refused.group(), ErrorGroup::Program);
    assert!(!refused.retryable());
    let decoded: SettingInvalidDetails = refused.details().expect("typed details decode");
    assert_eq!(decoded.key, "timeout.navigation");
    assert_eq!(decoded.reason, "must be positive");

    let uncertain = UncertainEffect {
        entry: "1".to_owned(),
        key: Some("charge-1".to_owned()),
        instruction: None,
        request: None,
        reason: "failed_after_send".to_owned(),
        first_command: Some("page.goto".to_owned()),
        since: SystemTime::UNIX_EPOCH,
    };
    let uncertain_error = Error::fake_with_details(
        ErrorCode::EFFECT_UNCERTAIN,
        "effect may have happened",
        &uncertain,
    );
    assert_eq!(uncertain_error.code(), ErrorCode::EFFECT_UNCERTAIN);
    assert_eq!(uncertain_error.group(), ErrorGroup::Page);
    assert!(!uncertain_error.retryable());
    let decoded_uncertain: UncertainEffect =
        uncertain_error.details().expect("uncertain details decode");
    assert_eq!(decoded_uncertain.key.as_deref(), Some("charge-1"));

    let bytes = StoredBytes::fake(b"hello".to_vec(), "text/plain");
    assert_eq!(bytes.content, b"hello");
    assert_eq!(bytes.content_type, "text/plain");
}

/// Leaves each key in `keys` uncertain on `run_id` after a sent navigation.
async fn leave_uncertain(engine: &TestEngine, run_id: &RunId, url: &str, keys: &[&str]) {
    let run = engine.connection().start().run_id(run_id).await.unwrap();
    let page = run.new_page().await.unwrap();
    for &key in keys {
        let page_ref = page.clone();
        let target = url.to_owned();
        let err = run
            .effect(key, move |_effect| async move {
                let _ = page_ref.goto(&target).await?;
                Err::<String, BoxError>("lost connection after submit".into())
            })
            .await
            .unwrap_err();
        let gf_err = err
            .downcast_ref::<Error>()
            .expect("uncertain effect returns Goodfetch Error");
        assert_eq!(gf_err.code(), ErrorCode::EFFECT_UNCERTAIN);
    }
    page.close().await.unwrap();
    run.stop().await.unwrap();
}

/// `TestEngine::reconcile` answers an uncertain Effect on the test engine:
/// `Happened` makes the next start of the same Run ID return `Reconciled`
/// without running the body; `DidNotHappen` drops the entry so the next start
/// performs the body and a subsequent start returns `Journal`.
/// Covers: story:11-170
#[test]
fn test_engine_reconcile_answers_uncertain_effects_for_next_start_of_same_run_id() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut caller = env.env_os();
    caller.insert("GOODFETCH_BROWSERS_PATH".into(), cache.into());
    let resolve: BTreeMap<String, Vec<String>> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let target_url = proving_ground.start_url("statuses/1").unwrap();

    real_time_runtime().block_on(async {
        let options = TestEngineOptions::new()
            .env(caller)
            .settings(
                Settings::new()
                    .set(network::RESOLVE, resolve)
                    .set(timeout::CLOSE, Duration::from_secs(30)),
            );
        let engine = TestEngine::start(options).await.unwrap();
        let run_id = RunId::parse("reconcile-run").unwrap();

        leave_uncertain(&engine, &run_id, &target_url, &["charge-1", "charge-2"]).await;

        engine
            .reconcile(&run_id, "charge-1", ReconciliationAnswer::Happened)
            .await
            .unwrap();
        engine
            .reconcile(&run_id, "charge-2", ReconciliationAnswer::DidNotHappen)
            .await
            .unwrap();

        let second = engine.connection().start().run_id(&run_id).await.unwrap();
        let res_1 = second
            .effect("charge-1", |_effect| async move {
                Err::<String, BoxError>("body must not run on reconciled effect".into())
            })
            .await
            .unwrap();
        assert!(
            matches!(res_1, EffectResult::Reconciled { .. }),
            "expected Reconciled, got {res_1:?}"
        );

        let res_2 = second
            .effect("charge-2", |_effect| async move {
                Ok::<String, BoxError>("redone-output".to_owned())
            })
            .await
            .unwrap();
        assert!(
            matches!(&res_2, EffectResult::Performed { output, .. } if output == "redone-output"),
            "expected Performed, got {res_2:?}"
        );
        second.stop().await.unwrap();

        let third = engine.connection().start().run_id(&run_id).await.unwrap();
        let res_2_journal = third
            .effect("charge-2", |_effect| async move {
                Err::<String, BoxError>("body must not run on journal hit".into())
            })
            .await
            .unwrap();
        assert!(
            matches!(&res_2_journal, EffectResult::Journal { output, .. } if output == "redone-output"),
            "expected Journal, got {res_2_journal:?}"
        );
        third.finish().await.unwrap();
        engine.close().await.unwrap();
    });
}

/// No catalog operation, MCP tool or skill offers `reconcile`: it belongs to
/// the testing kit alone (ADRs 0029, 0106).
/// Covers: story:11-170
#[test]
fn no_catalog_operation_mcp_tool_or_skill_offers_reconcile() {
    for product in [Product::Collie, Product::Foxhound] {
        for operation in operations_of(product) {
            assert!(
                !operation.name.contains("reconcile"),
                "catalog for {product:?} must not offer a reconcile operation, found {}",
                operation.name
            );
        }
    }

    for product in [Product::Collie, Product::Foxhound] {
        for profile in [
            ProfileName::Browser,
            ProfileName::Agent,
            ProfileName::Run,
            ProfileName::Code,
        ] {
            for tool in profile_tools(product, profile) {
                assert!(
                    !tool.name.contains("reconcile"),
                    "MCP tools ({product:?}/{profile:?}) must not offer reconcile, found {}",
                    tool.name
                );
            }
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let skills_dir = root.join("skills");
    if skills_dir.exists() {
        check_skills_have_no_reconcile(&skills_dir);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test inspecting skill files on disk"
)]
fn check_skills_have_no_reconcile(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_skills_have_no_reconcile(&path);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            let content = fs::read_to_string(&path).unwrap();
            assert!(
                !content.contains("reconcile(") && !content.contains("needs-you reconcile"),
                "skill file {} must not offer reconcile",
                path.display()
            );
        }
    }
}

/// The `test-util` feature across the Rust SDK crates builds test values alone
/// and enables no capability (ADRs 0069, 0087).
/// Covers: story:11-174
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test inspecting crate manifests and Cargo.toml feature tables"
)]
fn test_util_feature_builds_only_test_values_and_no_capability() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    // 1. Check Cargo.toml `[features] test-util` entries enable no capability crate.
    let expected_feature_deps: &[(&str, &[&str])] = &[
        ("crates/goodfetch-collie-client/Cargo.toml", &[]),
        (
            "crates/goodfetch-collie/Cargo.toml",
            &["dep:tempfile", "goodfetch-collie-client/test-util"],
        ),
        (
            "crates/foxhound/goodfetch-foxhound/Cargo.toml",
            &[
                "dep:data-encoding",
                "dep:tempfile",
                "goodfetch-collie/test-util",
                "goodfetch-collie-client/test-util",
            ],
        ),
    ];
    for &(rel_path, allowed) in expected_feature_deps {
        let content = fs::read_to_string(root.join(rel_path)).unwrap();
        let doc: toml::Value = toml::from_str(&content).unwrap();
        let deps: Vec<&str> = doc["features"]["test-util"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            deps, allowed,
            "`test-util` in {rel_path} must not pull in any capability dependency"
        );
    }

    // 2. Check no `testing` manifest member binds to any non-testing-kit catalog operation.
    assert_testing_manifest_entries(root);

    // 3. Verify `testing` module and `fake` constructors are gated behind `#[cfg(feature = "test-util")]`.
    for (rel_src, required_gate) in [
        (
            "crates/goodfetch-collie-client/src/lib.rs",
            "#[cfg(feature = \"test-util\")]\npub mod testing;",
        ),
        (
            "crates/goodfetch-collie/src/lib.rs",
            "#[cfg(feature = \"test-util\")]\npub mod testing;",
        ),
        (
            "crates/foxhound/goodfetch-foxhound/src/lib.rs",
            "#[cfg(feature = \"test-util\")]\npub mod testing;",
        ),
        (
            "crates/goodfetch-collie-client/src/field_values.rs",
            "#[cfg(feature = \"test-util\")]\nimpl<T> FieldValues<T>",
        ),
        (
            "crates/goodfetch-collie-client/src/run_view.rs",
            "#[cfg(feature = \"test-util\")]\nimpl StoredBytes",
        ),
    ] {
        let src = fs::read_to_string(root.join(rel_src)).unwrap();
        assert!(
            src.contains(required_gate),
            "{rel_src} must gate test values behind `#[cfg(feature = \"test-util\")]`"
        );
    }
}

/// Verifies every `testing` / fake manifest entry binds to no production
/// capability; only ADR 0105's SDK-only Foxhound testing-kit operations
/// (`crawl.run_handler`, `crawl.run_hook`) may carry an operation entry.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test inspecting SDK manifest TOML files on disk"
)]
fn assert_testing_manifest_entries(root: &Path) {
    let ops_by_name: BTreeMap<&str, Reach> = operations_of(Product::Foxhound)
        .map(|op| (op.name, op.reach))
        .collect();
    let allowed_testing_kit_ops: &[(&str, &str, &str)] = &[
        ("testing::TestEngine", "run_handler", "crawl.run_handler"),
        ("testing::TestEngine", "run_hook", "crawl.run_hook"),
    ];
    for &(_, _, op_name) in allowed_testing_kit_ops {
        assert_eq!(
            ops_by_name.get(op_name).copied(),
            Some(Reach::SdkOnly),
            "testing-kit operation `{op_name}` must remain Reach::SdkOnly"
        );
    }

    for rel_manifest in [
        "crates/goodfetch-collie-client/manifest.toml",
        "crates/goodfetch-collie/manifest.toml",
        "crates/foxhound/goodfetch-foxhound/manifest.toml",
    ] {
        let content = fs::read_to_string(root.join(rel_manifest)).unwrap();
        let doc: toml::Value = toml::from_str(&content).unwrap();
        let members = doc["member"].as_array().unwrap();
        for member in members {
            let receiver = member["receiver"].as_str().unwrap_or("");
            let name = member["member"].as_str().unwrap_or("");
            let is_test_util_item = receiver == "testing"
                || receiver.starts_with("testing::")
                || name == "fake"
                || name == "fake_with_details"
                || name == "with_unread";
            if !is_test_util_item {
                continue;
            }
            let entry = member["entry"].as_str().unwrap_or("none");
            let is_allowed_kit_op = rel_manifest
                == "crates/foxhound/goodfetch-foxhound/manifest.toml"
                && allowed_testing_kit_ops.contains(&(receiver, name, entry));
            assert!(
                entry == "none" || is_allowed_kit_op,
                "`test-util` item {receiver}::{name} in {rel_manifest} must not wrap a catalog operation ({entry})"
            );
            assert!(
                !ops_by_name.contains_key(name),
                "`test-util` item {receiver}::{name} matches a catalog capability"
            );
        }
    }
}
