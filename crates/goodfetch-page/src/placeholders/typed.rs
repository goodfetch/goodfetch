//! Typed form-fill Secret placeholder binding and resolution (`locator.fill`,
//! ADR 0092, tickets #733 and #734), including `code_source` two-factor code
//! lookup and Human pause handoff.

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::RunKeys;
use goodfetch_engine::secrets::{self, Purpose, RunSecrets, SecretError, secret_error};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallError, EngineContext};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::code_sources::{CODE_SOURCES, CodeSource};
use goodfetch_protocol::secrets::placeholders::{PlaceholderSource, SECRETS_PLACEHOLDERS};
use goodfetch_protocol::secrets::{SecretFailure, SecretInputRefusedReason};
use goodfetch_protocol::settings::{SESSION_RECOVERY_HUMAN_PAUSE, SettingsLayer};
use secrecy::SecretString;

use super::{Bound, host_of, is_tls_exception, secret_input_refused};
use crate::cdp::driver::PageDriver;
use crate::code_sources::{CodeSourceRequest, CodeSources, code_source_unavailable, kind_name};

/// Context for a Human pause raised when a `code_source` produced no code
/// within its window and `session.recovery.human_pause` is enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingCodePause {
    pub(crate) placeholder: String,
    pub(crate) source_name: String,
    pub(crate) provider: &'static str,
    pub(crate) reason: String,
}

/// Outcome of resolving a [`BoundSecret`]: either a value to type into the
/// field, or a request to raise a Human pause when a `code_source` produced no
/// code within its window and `session.recovery.human_pause` is enabled.
pub(crate) enum ResolvedSecret {
    Value(SecretString),
    NeedsHumanPause(PendingCodePause),
}

enum SecretTarget {
    Reference(Bound),
    CodeSource {
        placeholder: String,
        source_name: String,
        source: CodeSource,
        domains: Vec<String>,
        layer: Option<SettingsLayer>,
        human_pause: bool,
        sources: CodeSources,
    },
}

/// One Secret placeholder bound for typing into a form field (`locator.fill`,
/// ADR 0092, tickets #733 and #734).
pub(crate) struct BoundSecret {
    run: RunIdentity,
    engine: EngineContext,
    settings: Option<Resolved>,
    secrets: RunSecrets,
    target: SecretTarget,
}

/// Run identity, engine context, and key store passed to [`BoundSecret::bind`].
#[derive(Clone, Copy)]
pub(crate) struct BindRun<'a> {
    pub(crate) run: &'a RunIdentity,
    pub(crate) engine: &'a EngineContext,
    pub(crate) keys: &'a RunKeys,
}

impl BoundSecret {
    /// Binds `placeholder` for typing through `settings`, the page's Session's
    /// beneath its Run's.
    ///
    /// # Errors
    ///
    /// `secret_unbound` when no scope binds `placeholder`; `secret_unavailable`
    /// when `placeholder` names a `code_source` not configured in `code_sources`.
    pub(crate) fn bind(
        run_ctx: BindRun<'_>,
        settings: Option<&Resolved>,
        placeholder: &str,
        sources: &CodeSources,
    ) -> Result<Self, CallError> {
        let BindRun { run, engine, keys } = run_ctx;
        let Some(settings) = settings else {
            return Err(secret_error(&SecretError::Unbound {
                placeholder: placeholder.to_owned(),
                bound: Vec::new(),
            }));
        };
        let binding =
            secrets::binding(settings, placeholder).map_err(|error| secret_error(&error))?;
        let layer = settings
            .effective(&SECRETS_PLACEHOLDERS)
            .map(|effective| effective.layer);
        let target = match binding.source {
            PlaceholderSource::Reference { reference, .. } => SecretTarget::Reference(Bound {
                placeholder: placeholder.to_owned(),
                reference,
                domains: binding.domains,
                layer,
            }),
            PlaceholderSource::CodeSource(source_name) => {
                let raw_source = settings
                    .value(&CODE_SOURCES)
                    .as_object()
                    .and_then(|map| map.get(&source_name))
                    .ok_or_else(|| {
                        code_source_unavailable(
                            placeholder,
                            &source_name,
                            "code_source",
                            SecretFailure::NotConfigured,
                            format!("configure `code_sources.{source_name}`"),
                        )
                    })?;
                let source = CodeSource::read(raw_source).map_err(|error| {
                    code_source_unavailable(
                        placeholder,
                        &source_name,
                        "code_source",
                        SecretFailure::NotConfigured,
                        format!("fix `code_sources.{source_name}`: {error}"),
                    )
                })?;
                let human_pause = settings
                    .value(&SESSION_RECOVERY_HUMAN_PAUSE)
                    .as_bool()
                    .unwrap_or(true);
                SecretTarget::CodeSource {
                    placeholder: placeholder.to_owned(),
                    source_name,
                    source,
                    domains: binding.domains,
                    layer,
                    human_pause,
                    sources: sources.clone(),
                }
            }
        };
        Ok(Self {
            run: run.clone(),
            engine: engine.clone(),
            settings: Some(settings.clone()),
            secrets: keys.secrets().clone(),
            target,
        })
    }

    /// The Secret placeholder name (without `%…%` delimiters) bound here.
    pub(crate) fn placeholder(&self) -> &str {
        match &self.target {
            SecretTarget::Reference(bound) => &bound.placeholder,
            SecretTarget::CodeSource { placeholder, .. } => placeholder,
        }
    }

    /// Checks whether the target frame at `frame_url` on `page` may receive
    /// this Secret, before resolving its value: refuses with
    /// `secret_input_refused` when other code may read `page` or when
    /// `frame_url` is reached through `tls.accept_invalid_certs`, and with
    /// `secret_domain_not_allowed` when `frame_url`'s host is outside the
    /// placeholder's bound domains.
    pub(crate) fn admit(&self, page: &PageDriver, frame_url: &str) -> Result<(), CallError> {
        let host = host_of(frame_url);
        let (placeholder, reference_text, domains) = match &self.target {
            SecretTarget::Reference(bound) => (
                bound.placeholder.as_str(),
                bound.reference.to_string(),
                bound.domains.as_slice(),
            ),
            SecretTarget::CodeSource {
                placeholder,
                source_name,
                domains,
                ..
            } => (
                placeholder.as_str(),
                format!("code_source:{source_name}"),
                domains.as_slice(),
            ),
        };
        if page.access_info().other_code_may_read {
            return Err(secret_input_refused(
                placeholder.to_owned(),
                reference_text,
                host,
                SecretInputRefusedReason::OtherCodeMayRead,
            ));
        }
        if is_tls_exception(page, frame_url, &host) {
            return Err(secret_input_refused(
                placeholder.to_owned(),
                reference_text,
                host,
                SecretInputRefusedReason::InvalidCertificateException,
            ));
        }
        if !secrets::allowed(&host, domains) {
            let reference = match &self.target {
                SecretTarget::Reference(bound) => bound.reference.clone(),
                SecretTarget::CodeSource { source_name, .. } => {
                    SecretReference::parse(&format!("code_source:{source_name}"))
                        .expect("invariant: `code_source:<name>` is a valid Secret reference")
                }
            };
            return Err(secret_error(&SecretError::DomainNotAllowed {
                placeholder: placeholder.to_owned(),
                reference,
                domain: host,
                domains: domains.to_vec(),
            }));
        }
        Ok(())
    }

    /// Resolves this placeholder's value for `frame_url`, after [`Self::admit`].
    pub(crate) async fn resolve(&self, frame_url: &str) -> Result<ResolvedSecret, CallError> {
        match &self.target {
            SecretTarget::Reference(bound) => {
                let host = host_of(frame_url);
                let purpose = Purpose {
                    placeholder: &bound.placeholder,
                    domain: Some(&host),
                    domains: &bound.domains,
                    layer: bound.layer,
                    run_id: Some(self.run.id()),
                };
                self.secrets
                    .resolve(&bound.reference, &purpose)
                    .await
                    .map(ResolvedSecret::Value)
                    .map_err(|error| secret_error(&error))
            }
            SecretTarget::CodeSource {
                placeholder,
                source_name,
                source,
                layer,
                human_pause,
                sources,
                ..
            } => {
                let request = CodeSourceRequest {
                    placeholder,
                    source_name,
                    source,
                    secrets: &self.secrets,
                    run: &self.run,
                    engine: &self.engine,
                    settings: self.settings.as_ref(),
                    layer: *layer,
                };
                if let Some(code) = sources.fetch_code(&request).await? {
                    return Ok(ResolvedSecret::Value(code));
                }
                if *human_pause {
                    return Ok(ResolvedSecret::NeedsHumanPause(PendingCodePause {
                        placeholder: placeholder.clone(),
                        source_name: source_name.clone(),
                        provider: kind_name(&source.kind),
                        reason: format!(
                            "No two-factor code arrived from code source `{source_name}` for `{placeholder}`"
                        ),
                    }));
                }
                Err(code_source_unavailable(
                    placeholder,
                    source_name,
                    kind_name(&source.kind),
                    SecretFailure::NoCode,
                    "Check the code source sender, pattern and window, or enable `session.recovery.human_pause` to enter the code manually.",
                ))
            }
        }
    }
}
