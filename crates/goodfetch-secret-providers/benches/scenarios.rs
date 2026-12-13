//! Deterministic benchmark scenarios for `goodfetch-secret-providers`
//! (ADR 0071): building the six external Secret providers from resolved
//! settings and validating provider configurations (`SecretProvider::check_config`).

use std::collections::BTreeMap;
use std::ffi::OsString;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::secrets::ProviderInputs;
use goodfetch_engine::settings::{Layers, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_secret_providers::{
    AwsSecretsManager, AzureKeyVault, Bitwarden, GcpSecretManager, OnePassword, Vault, contribution,
};

pub(crate) fn check_provider_configs(repeats: usize) -> usize {
    let resolved = resolve(&Layers::default(), Product::Collie, Product::Collie)
        .expect("invariant: default settings resolve");
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let blocking = owner.blocking_threads();

    let mut env = BTreeMap::new();
    env.insert(
        OsString::from("VAULT_TOKEN"),
        OsString::from("test-token-value"),
    );
    env.insert(OsString::from("AWS_REGION"), OsString::from("eu-west-3"));
    env.insert(
        OsString::from("AWS_ACCESS_KEY_ID"),
        OsString::from("bench-access-key-placeholder"),
    );
    env.insert(
        OsString::from("AWS_SECRET_ACCESS_KEY"),
        OsString::from("bench-secret-key-placeholder"),
    );

    let inputs = ProviderInputs {
        settings: &resolved,
        environment: &env,
        clock: Clock::system(),
        blocking: &blocking,
        endpoint_keys: None,
    };

    let mut checked = 0usize;
    let _contrib = contribution();
    for _ in 0..repeats {
        let providers: [Box<dyn goodfetch_engine::secrets::SecretProvider>; 6] = [
            Box::new(OnePassword::configured(inputs.settings, env.clone())),
            Box::new(Bitwarden::configured(inputs.settings, env.clone())),
            Box::new(Vault::configured(&inputs)),
            Box::new(AwsSecretsManager::configured(&inputs)),
            Box::new(GcpSecretManager::configured(&inputs)),
            Box::new(AzureKeyVault::configured(&inputs)),
        ];
        for provider in &providers {
            match provider.check_config() {
                Ok(()) => checked += 1,
                Err(problem) => checked += usize::from(!problem.fix.is_empty()),
            }
        }
    }
    assert!(checked > 0, "provider configuration checks must execute");
    checked
}
