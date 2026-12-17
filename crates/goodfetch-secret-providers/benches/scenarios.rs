//! Deterministic benchmark scenarios for `goodfetch-secret-providers`
//! (ADR 0071): building the six external Secret providers from resolved
//! settings and validating provider configurations (`SecretProvider::check_config`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::time::SystemTime;

use goodfetch_engine::Contribution;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::secrets::ProviderInputs;
use goodfetch_engine::settings::{Layers, Resolved, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_secret_providers::{
    AwsSecretsManager, AzureKeyVault, Bitwarden, GcpSecretManager, OnePassword, Vault, contribution,
};

pub(crate) struct ProviderFixture {
    repeats: usize,
    resolved: Resolved,
    owner: TaskOwner,
    env: BTreeMap<OsString, OsString>,
    runtime: tokio::runtime::Runtime,
    _contrib: Contribution,
}

pub(crate) fn provider_fixture(repeats: usize) -> ProviderFixture {
    let resolved = resolve(&Layers::default(), Product::Collie, Product::Collie)
        .expect("invariant: default settings resolve");
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("invariant: current-thread paused runtime builds");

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

    ProviderFixture {
        repeats,
        resolved,
        owner,
        env,
        runtime,
        _contrib: contribution(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "benchmark scenario uses deterministic paused clock (ADR 0059, ADR 0071)"
)]
pub(crate) fn check_provider_configs(fixture: &ProviderFixture) -> usize {
    let _runtime = fixture.runtime.enter();
    let blocking = fixture.owner.blocking_threads();
    let inputs = ProviderInputs {
        settings: &fixture.resolved,
        environment: &fixture.env,
        clock: Clock::paused(SystemTime::UNIX_EPOCH),
        blocking: &blocking,
        endpoint_keys: None,
    };

    let mut checked = 0usize;
    for _ in 0..fixture.repeats {
        let providers: [Box<dyn goodfetch_engine::secrets::SecretProvider>; 6] = [
            Box::new(OnePassword::configured(
                inputs.settings,
                fixture.env.clone(),
            )),
            Box::new(Bitwarden::configured(inputs.settings, fixture.env.clone())),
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
