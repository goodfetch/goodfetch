//! Daemon group enforcement in the Secret-provider driver (ADR 0055, #672):
//! a Daemon group refuses the OS keychain (`keychain:`) and the encrypted
//! local file (`secretfile:`) for `run_state.key_reference` and rotating
//! credentials (`secrets.resolve_each_use`), failing with
//! `secret_provider_not_shared` naming a shared Secret provider as the fix;
//! a shared provider works in a group, and a single machine still defaults
//! to and accepts the OS keychain and encrypted local file.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::secret_reference::Provider;
use goodfetch_protocol::secrets::{
    RUN_STATE_KEY_REFERENCE, SECRET_PROVIDER_NOT_SHARED, SECRETS_RESOLVE_EACH_USE,
};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::{TestEnv, runtime};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::{Counting, answering, driver_with, for_the_key, reference, run_under};
use crate::mask::Redaction;
use crate::secrets::{Keychain, Purpose, SecretError, secret_error};
use crate::settings::{Layers, Resolved, Values, resolve};

fn settings_with(run: &Value) -> Resolved {
    resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                run.as_object().unwrap(),
                Product::Collie,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap()
}

fn in_memory_keychain() -> Keychain {
    let store: Arc<keyring_core::CredentialStore> = keyring_core::mock::Store::new().unwrap();
    Keychain::of(store)
}

/// In a Daemon group, `run_state.key_reference` set to `keychain:` or
/// `secretfile:` fails with `secret_provider_not_shared` naming a shared
/// Secret provider in its fix, without calling the provider.
///
/// Covers: `error:secret_provider_not_shared`, `setting:run_state.key_reference`
#[rstest]
#[case::keychain("keychain:goodfetch/run-state-key", "keychain")]
#[case::secretfile("secretfile:run-state-key", "secretfile")]
fn daemon_group_refuses_local_only_key_reference(#[case] raw: &str, #[case] provider: &str) {
    let env = TestEnv::new();
    runtime().block_on(async {
        let secrets = driver_with(&env, &[], in_memory_keychain());
        secrets.set_in_group(true);
        let run = secrets.for_run_with(Duration::from_secs(5), Redaction::On);

        let err = run
            .resolve(&reference(raw), &for_the_key(None, &[]))
            .await
            .unwrap_err();
        let SecretError::ProviderNotShared {
            placeholder,
            reference: refused_ref,
            fix,
        } = &err
        else {
            panic!("expected ProviderNotShared, got {err:?}");
        };
        assert_eq!(placeholder, RUN_STATE_KEY_REFERENCE.name);
        assert_eq!(refused_ref.as_str(), raw);
        assert!(
            fix.contains("shared Secret provider"),
            "fix must name a shared Secret provider: {fix}"
        );

        let wire = secret_error(&err);
        assert_eq!(wire.code(), SECRET_PROVIDER_NOT_SHARED.name);
        let details = wire.details().expect("details present");
        assert_eq!(details["provider"], json!(provider));
        assert_eq!(details["reference"], json!(raw));
        assert_eq!(details["placeholder"], json!(RUN_STATE_KEY_REFERENCE.name));
        assert!(
            details["fix"]
                .as_str()
                .unwrap()
                .contains("shared Secret provider")
        );

        let make_err = secrets.make_key(&reference(raw)).await.unwrap_err();
        assert!(
            matches!(make_err, SecretError::ProviderNotShared { .. }),
            "make_key must also refuse in a group: {make_err:?}"
        );
    });
}

/// In a Daemon group, a rotating credential listed in
/// `secrets.resolve_each_use` with a local-only provider (`keychain:` or
/// `secretfile:`) fails with `secret_provider_not_shared`, both at startup
/// validation and at resolution; a shared provider works.
///
/// Covers: `error:secret_provider_not_shared`, `setting:secrets.resolve_each_use`
#[rstest]
#[case::keychain("keychain:oauth/refresh", "keychain")]
#[case::secretfile("secretfile:oauth-refresh", "secretfile")]
fn daemon_group_refuses_local_only_rotating_credential(#[case] raw: &str, #[case] provider: &str) {
    let env = TestEnv::new();
    runtime().block_on(async {
        let vault = Arc::new(Counting::default());
        let secrets = answering(
            driver_with(&env, &[], in_memory_keychain()),
            Provider::Vault,
            vault,
        );
        secrets.set_in_group(true);

        let settings = settings_with(&json!({
            "secrets": {
                "resolve_each_use": [raw, "vault:secret/oauth#refresh"]
            }
        }));
        let driver_err = secrets.check_rotating_providers(&settings).unwrap_err();
        let driver_wire = secret_error(&driver_err);
        assert_eq!(driver_wire.code(), SECRET_PROVIDER_NOT_SHARED.name);
        let driver_details = driver_wire.details().expect("details present");
        assert_eq!(
            driver_details["placeholder"],
            json!(SECRETS_RESOLVE_EACH_USE.name)
        );
        assert_eq!(driver_details["provider"], json!(provider));
        assert_eq!(driver_details["reference"], json!(raw));

        let run = run_under(&secrets, &settings);

        let startup_err = run.check_rotating_providers().unwrap_err();
        let wire = secret_error(&startup_err);
        assert_eq!(wire.code(), SECRET_PROVIDER_NOT_SHARED.name);
        let details = wire.details().expect("details present");
        assert_eq!(details["placeholder"], json!(SECRETS_RESOLVE_EACH_USE.name));
        assert_eq!(details["provider"], json!(provider));
        assert_eq!(details["reference"], json!(raw));

        let resolve_err = run
            .resolve(
                &reference(raw),
                &Purpose {
                    placeholder: "oauth_refresh",
                    domain: Some("auth.example"),
                    domains: &["auth.example".to_owned()],
                    layer: None,
                    run_id: None,
                },
            )
            .await
            .unwrap_err();
        let resolve_wire = secret_error(&resolve_err);
        assert_eq!(resolve_wire.code(), SECRET_PROVIDER_NOT_SHARED.name);
        let resolve_details = resolve_wire.details().expect("details present");
        assert_eq!(resolve_details["placeholder"], json!("oauth_refresh"));
        assert_eq!(resolve_details["provider"], json!(provider));

        // Positive control: a shared provider works for a rotating credential in the group.
        let shared = run
            .resolve(
                &reference("vault:secret/oauth#refresh"),
                &Purpose {
                    placeholder: "oauth_refresh",
                    domain: Some("auth.example"),
                    domains: &["auth.example".to_owned()],
                    layer: None,
                    run_id: None,
                },
            )
            .await
            .expect("a shared provider resolves a rotating credential in a group");
        assert_eq!(
            shared.expose_secret(),
            "value of vault:secret/oauth#refresh"
        );
    });
}

/// On a single machine (outside a Daemon group), `keychain:` and
/// `secretfile:` are still accepted for `run_state.key_reference` and
/// `secrets.resolve_each_use`.
#[test]
fn single_machine_accepts_local_only_providers_for_key_and_rotating_credentials() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let secrets = driver_with(&env, &[], in_memory_keychain());
        assert!(!secrets.in_group());

        let settings = settings_with(&json!({
            "secrets": {
                "resolve_each_use": ["keychain:goodfetch/run-state-key"]
            }
        }));
        secrets
            .check_rotating_providers(&settings)
            .expect("single machine allows local-only rotating credential on Secrets");
        let run = run_under(&secrets, &settings);
        run.check_rotating_providers()
            .expect("single machine allows local-only rotating credential");

        secrets
            .make_key(&reference("keychain:goodfetch/run-state-key"))
            .await
            .expect("single machine makes default keychain key");
        let resolved = run
            .resolve(
                &reference("keychain:goodfetch/run-state-key"),
                &for_the_key(None, &[]),
            )
            .await
            .expect("single machine resolves keychain key");
        assert_ne!(resolved.expose_secret(), "");
    });
}
