//! The Secret provider (ADRs 0015, 0033, 0092 and 0129): its one primitive,
//! `secret.resolve`, which resolves a Secret reference under the scheme the
//! Plugin's manifest declares, and the driver that calls it under
//! `timeout.secret`, wraps its answer immediately in a zeroizing
//! `SecretString`, accounts for the call to the Run, and maps any failure to
//! `ProviderFailure` without ever logging or returning the Plugin's raw text.

use goodfetch_protocol::plugin::secret::{
    SECRET_RESOLVE, SecretResolveParams, SecretResolveResult,
};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::{SECRET_UNAVAILABLE, TIMEOUT_SECRET};
use secrecy::SecretString;

use super::accounted::{self, RefusalPhase};
use super::{Accounts, PluginCall, Primitive};
use crate::clock::Clock;
use crate::deadline::Deadline;
use crate::plugin_host::instance::{CallFailure, CallOptions, PluginInstance};
use crate::secrets::ProviderFailure;
use crate::settings::Resolved;
use crate::wire::Received;

/// The deadline for a `secret.resolve` call under `settings` (or
/// `timeout.secret`'s catalog default when `settings` is `None`).
#[must_use]
pub fn secret_deadline(settings: Option<&Resolved>) -> Deadline {
    Deadline::of_resolved(settings, &TIMEOUT_SECRET)
}

/// A Secret provider a process Plugin implements, through its instance.
#[derive(Clone, Debug)]
pub struct ProcessSecretProvider {
    name: String,
    instance: PluginInstance,
}

impl ProcessSecretProvider {
    /// The Secret provider `name`, which `instance` answers for.
    #[must_use]
    pub fn new(name: String, instance: PluginInstance) -> Self {
        Self { name, instance }
    }

    /// Its Plugin name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Calls `secret.resolve` for `params` under `deadline` on the process
    /// Plugin instance.
    ///
    /// # Errors
    ///
    /// [`CallFailure`] on deadline expiry, refusal, malformed reply, answered
    /// error, or unavailable Plugin instance.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the in-flight call on the underlying
    /// [`PluginInstance`].
    pub async fn resolve_under(
        &self,
        params: &SecretResolveParams,
        deadline: &Deadline,
    ) -> Result<Received, CallFailure> {
        self.instance
            .call_under(SECRET_RESOLVE, params, CallOptions::read(deadline.clone()))
            .await
    }
}

/// The Secret provider's driver: it calls one implementation under
/// `timeout.secret`, wraps its answer immediately in a `SecretString`,
/// accounts for the call (recording only the plugin, method, class, time and
/// outcome, never the answer), and translates any failure into
/// [`ProviderFailure`] without logging or returning raw Plugin text.
pub struct SecretProviderDriver<'a> {
    implementation: &'a ProcessSecretProvider,
    accounts: &'a dyn Accounts,
    clock: &'a Clock,
    deadline: &'a Deadline,
}

impl<'a> SecretProviderDriver<'a> {
    /// The driver of `implementation`, whose calls go to `accounts`, the
    /// Run's, and wait on `clock` until `deadline`, which `timeout.secret`
    /// sets.
    #[must_use]
    pub fn new(
        implementation: &'a ProcessSecretProvider,
        accounts: &'a dyn Accounts,
        clock: &'a Clock,
        deadline: &'a Deadline,
    ) -> Self {
        Self {
            implementation,
            accounts,
            clock,
            deadline,
        }
    }

    /// Resolves `reference` through the Secret provider. The call is charged
    /// before it goes and recorded once it ended, however it ended
    /// ([`Accounts`]). Neither the answer nor any raw Plugin text is ever
    /// logged or returned in an error.
    ///
    /// # Errors
    ///
    /// [`ProviderFailure::Refused`] when the call is refused by Usage, fails
    /// in the provider, times out, returns an unexpected shape, or when the
    /// Plugin cannot be reached.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the call; a call dropped once it went
    /// stays charged, with no time and no line in the Run trace.
    pub async fn resolve(
        &self,
        reference: &SecretReference,
    ) -> Result<SecretString, ProviderFailure> {
        let plugin = self.implementation.name();
        let call = PluginCall::of(plugin, Primitive::SecretResolve);
        Box::pin(accounted::run(
            call,
            self.accounts,
            self.clock,
            self.ask(reference),
            |_| Some(SECRET_UNAVAILABLE.name),
            |phase, refused| {
                let action = match phase {
                    RefusalPhase::BeforeCall => "calling",
                    RefusalPhase::AfterCall => "the time taken by",
                };
                ProviderFailure::Refused {
                    fix: format!(
                        "The Run's Usage refused {action} Secret provider `{plugin}` ({}); raise the Limit or wait for its next period.",
                        refused.code(),
                    ),
                }
            },
        ))
        .await
    }

    /// Sends `secret.resolve` and parses `{ value }` into a `SecretString`,
    /// never logging or returning any raw Plugin text.
    async fn ask(&self, reference: &SecretReference) -> Result<SecretString, ProviderFailure> {
        let plugin = self.implementation.name();
        let params = SecretResolveParams {
            reference: reference.as_str().to_owned(),
            handler: None,
        };
        let answer = self
            .implementation
            .resolve_under(&params, self.deadline)
            .await;
        let received = match answer {
            Ok(received) => received,
            Err(failure) => {
                let kind = match failure {
                    CallFailure::Answered(_) => "answered_error",
                    CallFailure::Malformed(_) => "malformed",
                    CallFailure::DeadlineExceeded(_) => "deadline_exceeded",
                    CallFailure::Refused(_) => "refused",
                    CallFailure::Unavailable(_) => "unavailable",
                };
                tracing::warn!(
                    plugin,
                    reference = reference.as_str(),
                    failure = kind,
                    "a Secret provider Plugin failed to resolve a reference"
                );
                return Err(ProviderFailure::Refused {
                    fix: format!(
                        "The Secret provider Plugin `{plugin}` failed to resolve `{reference}` ({kind}); check the Plugin and its configuration."
                    ),
                });
            }
        };
        let result = received.read::<SecretResolveResult>().map_err(|_| {
            tracing::warn!(
                plugin,
                reference = reference.as_str(),
                "a Secret provider Plugin's answer is not `{{ value }}`"
            );
            ProviderFailure::Refused {
                fix: format!(
                    "The Secret provider Plugin `{plugin}` returned an answer for `{reference}` that is not `{{ value }}`; fix or update the Plugin."
                ),
            }
        })?;
        Ok(SecretString::from(result.value))
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "in-process unit test drives SecretProviderDriver on a paused Clock (ADR 0059)"
)]
mod tests {
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    use futures_util::future::BoxFuture;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::plugin::PluginManifest;
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::secret_reference::SecretReference;
    use goodfetch_protocol::secrets::TIMEOUT_SECRET;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_protocol::usage::LIMIT_REACHED;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::{ProcessSecretProvider, SecretProviderDriver};
    use crate::call_error::CallError;
    use crate::clock::Clock;
    use crate::deadline::Deadline;
    use crate::plugin_gate::PluginFetch;
    use crate::plugin_host::instance::{InMemoryPlugin, PluginInstance, Scope};
    use crate::plugin_kinds::{Accounts, PluginCall};
    use crate::secrets::ProviderFailure;
    use crate::settings::{Layers, resolve};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    struct RefusingAccounts {
        refuse_start: bool,
        refuse_end: bool,
    }

    impl Accounts for RefusingAccounts {
        fn call_starts<'call>(
            &'call self,
            _call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            let refuse = self.refuse_start;
            Box::pin(async move {
                if refuse {
                    Err(CallError::new(&LIMIT_REACHED, "calls limit", &()))
                } else {
                    Ok(())
                }
            })
        }

        fn call_ended<'call>(
            &'call self,
            _call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            let refuse = self.refuse_end;
            Box::pin(async move {
                if refuse {
                    Err(CallError::new(&LIMIT_REACHED, "time limit", &()))
                } else {
                    Ok(())
                }
            })
        }
    }

    #[test]
    fn usage_refusals_keep_distinct_zero_leakage_messages() {
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH);
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let resolved = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
            let fetch = PluginFetch::of(
                &resolved,
                "acme-vault-plugin",
                clock,
                owner.blocking_threads(),
            )
            .unwrap();
            let manifest = PluginManifest::read(
                json!({
                    "manifest_version": "0.1",
                    "name": "acme-vault-plugin",
                    "version": "1.0.0",
                    "kinds": ["secret"],
                    "protocol": { "min": "0.1", "max": "0.1" },
                    "entrypoint": "plugin",
                    "network_level": "none",
                    "scheme": "acme-vault",
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            let (instance, mut peer) = PluginInstance::start_in_memory(
                &owner,
                InMemoryPlugin {
                    manifest,
                    product: Product::Collie,
                    fetch: Arc::new(fetch),
                    clock,
                    spend: None,
                },
                Scope::Run(RunId::parse("secret-refusal-run").unwrap()),
            );
            owner.spawn(async move {
                let mut reader = BufReader::new(peer.from_engine);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let hello: Value = serde_json::from_str(&line).unwrap();
                let hello_reply = json!({
                    "jsonrpc": "2.0",
                    "id": hello["id"],
                    "result": {
                        "protocol_version": "0.1",
                        "name": "acme-vault-plugin",
                        "version": "1.0.0",
                        "kinds": [{ "kind": "secret", "capabilities": ["resolve"] }],
                        "network_level": "none",
                    }
                });
                peer.to_engine
                    .write_all(format!("{hello_reply}\n").as_bytes())
                    .await
                    .unwrap();
                line.clear();
                if reader.read_line(&mut line).await.unwrap() > 0 {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let ok_reply = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "value": "TOP_SECRET_CANARY_VALUE" },
                    });
                    peer.to_engine
                        .write_all(format!("{ok_reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
            });

            let provider = ProcessSecretProvider::new("acme-vault-plugin".to_owned(), instance);
            let deadline = Deadline::given(&TIMEOUT_SECRET, 5_000, SettingsLayer::Default);
            let reference = SecretReference::parse("plugin:acme-vault:db-pass").unwrap();

            let pre = SecretProviderDriver::new(
                &provider,
                &RefusingAccounts {
                    refuse_start: true,
                    refuse_end: false,
                },
                &clock,
                &deadline,
            )
            .resolve(&reference)
            .await
            .expect_err("pre-call refusal must fail");
            let ProviderFailure::Refused { fix: pre_fix } = pre else {
                panic!("expected ProviderFailure::Refused, got {pre:?}");
            };
            assert!(pre_fix.contains("refused calling Secret provider `acme-vault-plugin`"));
            assert!(pre_fix.contains(LIMIT_REACHED.name));

            let post = SecretProviderDriver::new(
                &provider,
                &RefusingAccounts {
                    refuse_start: false,
                    refuse_end: true,
                },
                &clock,
                &deadline,
            )
            .resolve(&reference)
            .await
            .expect_err("post-call refusal must fail");
            let ProviderFailure::Refused { fix: post_fix } = post else {
                panic!("expected ProviderFailure::Refused, got {post:?}");
            };
            assert!(
                post_fix.contains("refused the time taken by Secret provider `acme-vault-plugin`")
            );
            assert!(post_fix.contains(LIMIT_REACHED.name));
            assert!(!post_fix.contains("TOP_SECRET_CANARY_VALUE"));

            owner.stop().await;
        });
    }
}
