//! The Secret placeholders a `page.request` carries in its header values
//! and its JSON body's strings (ADR 0092): each bound when the call starts,
//! through the nearest scope's `secrets.placeholders`, and its value added
//! at step 7 of the page's interception, at each hop of the request whose
//! host is on the placeholder's bound domains, after every page script and
//! service worker. A hop outside them is never sent: the request fails with
//! `secret_domain_not_allowed`, so a redirect to another domain carries no
//! value there. A request with no placeholder costs nothing more.
//!
//! Size: one concern, binding, domain-checking and resolving Secret
//! placeholders for headers and JSON bodies across `page.request`, routes and
//! crawl navigations.

use std::collections::BTreeMap;

use goodfetch_engine::hostile_input::check_header_value;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::RunKeys;
use goodfetch_engine::secrets::{self, Purpose, RunSecrets, SecretError, secret_error};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallError, EngineContext, named};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::{JsonSecret, PageRequestParams, SecretHeader};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::code_sources::{CODE_SOURCES, CodeSource};
use goodfetch_protocol::secrets::placeholders::{PlaceholderSource, SECRETS_PLACEHOLDERS};
use goodfetch_protocol::secrets::{
    SECRET_INPUT_REFUSED, SecretFailure, SecretInputRefusedDetails, SecretInputRefusedReason,
};
use goodfetch_protocol::settings::{SESSION_RECOVERY_HUMAN_PAUSE, SettingsLayer};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use crate::cdp::driver::PageDriver;
use crate::cdp::{self, ContinueRequest, RequestHeaders};
use crate::code_sources::{CodeSourceRequest, CodeSources, code_source_unavailable, kind_name};

/// Secret placeholder headers bound to their nearest scope's
/// `secrets.placeholders` (ADRs 0092 and 0104), shared by `page.request`,
/// route overrides, browser-tier crawl navigations and Foxhound's HTTP fetch
/// tiers: checked against each hop's URL before any value is resolved or sent,
/// failing with `secret_domain_not_allowed` on a hop outside the bound domains.
pub struct HeaderPlaceholders {
    run: RunIdentity,
    secrets: RunSecrets,
    headers: Vec<Header>,
}

impl HeaderPlaceholders {
    /// Binds `secret_headers` through `settings`, resolving later through
    /// `keys` for `run`; returns `None` when `secret_headers` is empty.
    ///
    /// # Errors
    ///
    /// `secret_unbound` for an unbound placeholder; `header_value_invalid` for
    /// a header name, prefix or username holding CR, LF or NUL;
    /// `invalid_params` for a duplicate case-insensitive header name, a Basic
    /// username holding a colon, or a placeholder bound to a TOTP seed or code
    /// source.
    pub fn bind(
        (run, keys): (&RunIdentity, &RunKeys),
        settings: Option<&Resolved>,
        secret_headers: &BTreeMap<String, SecretHeader>,
    ) -> Result<Option<Self>, CallError> {
        Self::bind_with_secrets((run, keys.secrets()), settings, secret_headers)
    }

    pub(crate) fn bind_with_secrets(
        (run, secrets): (&RunIdentity, &RunSecrets),
        settings: Option<&Resolved>,
        secret_headers: &BTreeMap<String, SecretHeader>,
    ) -> Result<Option<Self>, CallError> {
        if secret_headers.is_empty() {
            return Ok(None);
        }
        let headers = secret_headers
            .iter()
            .map(|(name, header)| {
                check_header_value(name, name).map_err(|refused| refused.error())?;
                let named_twice = secret_headers
                    .keys()
                    .filter(|other| other.eq_ignore_ascii_case(name))
                    .count()
                    > 1;
                if named_twice {
                    return Err(invalid(format!(
                        "the header `{name}` is named twice in `{}`",
                        named::parameter("secret_headers"),
                    )));
                }
                header_of(name, header, |placeholder| bound(settings, placeholder))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(Self {
            run: run.clone(),
            secrets: secrets.clone(),
            headers,
        }))
    }

    /// Whether `name` is one of these bound headers, compared ASCII
    /// case-insensitively.
    #[must_use]
    pub fn contains_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|header| header.name.eq_ignore_ascii_case(name))
    }

    /// Checks whether a hop to `url` may carry every bound header's secret,
    /// before any value is resolved or sent.
    ///
    /// # Errors
    ///
    /// `secret_domain_not_allowed` when the hop's host is outside any bound
    /// placeholder's domains.
    pub fn admit(&self, url: &str) -> Result<(), CallError> {
        self.admit_for_hop(url, false)
    }

    /// Checks whether a hop to `url` may carry every bound header's secret
    /// that survives onto this hop: when `drop_authorization` is set (after a
    /// cross-origin redirect; ADRs 0104 and 0118), `Authorization` is dropped
    /// rather than checked against its binding, so a cross-origin hop outside
    /// its domains drops the header instead of raising
    /// `secret_domain_not_allowed`.
    ///
    /// # Errors
    ///
    /// `secret_domain_not_allowed` when the hop's host is outside any
    /// remaining bound placeholder's domains.
    pub fn admit_for_hop(&self, url: &str, drop_authorization: bool) -> Result<(), CallError> {
        let host = host_of(url);
        for header in &self.headers {
            if drop_authorization && header.name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            if !secrets::allowed(&host, &header.bound.domains) {
                return Err(secret_error(&SecretError::DomainNotAllowed {
                    placeholder: header.bound.placeholder.clone(),
                    reference: header.bound.reference.clone(),
                    domain: host,
                    domains: header.bound.domains.clone(),
                }));
            }
        }
        Ok(())
    }

    /// Resolves every bound header for the admitted hop to `url`, registering
    /// each resolved value (and its Basic form) with the Run's `Mask` and
    /// verifying no value contains CR, LF or NUL.
    ///
    /// # Errors
    ///
    /// Secret resolution failures (`secret_unavailable`, etc.) or
    /// `header_value_invalid`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons pending resolutions; resolved values stay
    /// registered in the Run's `Mask`.
    pub async fn resolve_for(&self, url: &str) -> Result<Vec<(String, SecretString)>, CallError> {
        self.resolve_for_hop(url, false).await
    }

    /// Resolves every bound header that survives onto the admitted hop to
    /// `url`, skipping `Authorization` when `drop_authorization` is set.
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_for`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::resolve_for`].
    pub async fn resolve_for_hop(
        &self,
        url: &str,
        drop_authorization: bool,
    ) -> Result<Vec<(String, SecretString)>, CallError> {
        let host = host_of(url);
        let mut resolved = Vec::with_capacity(self.headers.len());
        for header in &self.headers {
            if drop_authorization && header.name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            let purpose = Purpose {
                placeholder: &header.bound.placeholder,
                domain: Some(&host),
                domains: &header.bound.domains,
                layer: header.bound.layer,
                run_id: Some(self.run.id()),
            };
            let value = self
                .secrets
                .resolve(&header.bound.reference, &purpose)
                .await
                .map_err(|error| secret_error(&error))?;
            let built = header.form.build(&value);
            check_header_value(&header.name, built.expose_secret())
                .map_err(|refused| refused.error())?;
            resolved.push((header.name.clone(), built));
        }
        Ok(resolved)
    }

    /// Resolves and injects these headers into `headers` (a list of HTTP
    /// request headers) for the admitted hop to `url`, replacing any existing
    /// header of the same name (case-insensitively).
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_for`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::resolve_for`].
    pub async fn apply_to_headers(
        &self,
        url: &str,
        headers: &mut Vec<(String, String)>,
    ) -> Result<(), CallError> {
        self.apply_to_headers_for_hop(url, false, headers).await
    }

    /// As [`Self::apply_to_headers`], dropping `Authorization` when
    /// `drop_authorization` is set (after a cross-origin hop; ADRs 0104, 0118).
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_for`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::resolve_for`].
    pub async fn apply_to_headers_for_hop(
        &self,
        url: &str,
        drop_authorization: bool,
        headers: &mut Vec<(String, String)>,
    ) -> Result<(), CallError> {
        if drop_authorization {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case("authorization"));
        }
        let resolved = self.resolve_for_hop(url, drop_authorization).await?;
        if resolved.is_empty() {
            return Ok(());
        }
        headers.retain(|(existing, _)| {
            !resolved
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(existing))
        });
        for (name, value) in resolved {
            headers.push((name, value.expose_secret().to_owned()));
        }
        Ok(())
    }

    /// Resolves and injects these headers into `command` for the admitted hop
    /// to `url`, replacing any existing header of the same name (case-insensitively).
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_for`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::resolve_for`].
    pub(crate) async fn fill_command(
        &self,
        url: &str,
        sent: RequestHeaders<'_>,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        self.fill_command_for_hop(url, false, sent, command).await
    }

    /// Resolves and injects these headers into `command` for the admitted hop
    /// to `url`, replacing any existing header of the same name (case-insensitively).
    /// When `drop_authorization` is set, strips any carried `Authorization`
    /// header and skips injecting it.
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_for`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::resolve_for`].
    pub(crate) async fn fill_command_for_hop(
        &self,
        url: &str,
        drop_authorization: bool,
        sent: RequestHeaders<'_>,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        let resolved = self.resolve_for_hop(url, drop_authorization).await?;
        let must_strip_auth = drop_authorization
            && (command.headers.as_ref().map_or_else(
                || {
                    sent.iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                },
                |entries| {
                    entries
                        .iter()
                        .any(|entry| entry.name.eq_ignore_ascii_case("authorization"))
                },
            ));
        if resolved.is_empty() && !must_strip_auth {
            return Ok(());
        }
        let mut entries = command.headers.take().unwrap_or_else(|| {
            sent.iter()
                .map(|(name, value)| cdp::Header {
                    name: name.to_owned(),
                    value: value.to_owned(),
                })
                .collect()
        });
        if drop_authorization {
            entries.retain(|entry| !entry.name.eq_ignore_ascii_case("authorization"));
        }
        entries.retain(|entry| {
            !resolved
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(&entry.name))
        });
        for (name, value) in resolved {
            entries.push(cdp::Header {
                name,
                value: value.expose_secret().to_owned(),
            });
        }
        command.headers = Some(entries);
        Ok(())
    }

    /// The first bound placeholder among these headers, if any.
    fn first_bound(&self) -> Option<&Bound> {
        self.headers.first().map(|header| &header.bound)
    }

    /// The `(header_name, bound_domains)` pairs of these headers.
    fn header_domains(&self) -> Vec<(String, Vec<String>)> {
        self.headers
            .iter()
            .map(|header| (header.name.clone(), header.bound.domains.clone()))
            .collect()
    }
}

/// The Secret placeholders a `page.request` or route override carries, bound.
pub(crate) struct Placeholders {
    /// The Run whose Secrets resolve their values.
    run: RunIdentity,
    /// Its Secrets.
    secrets: RunSecrets,
    /// The headers whose value holds one, shared with [`HeaderPlaceholders`].
    headers: Option<HeaderPlaceholders>,
    /// The JSON body whose strings hold them, when any does.
    json: Option<JsonBody>,
}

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

impl BoundSecret {
    /// Binds `placeholder` for typing through `settings`, the page's Session's
    /// beneath its Run's.
    ///
    /// # Errors
    ///
    /// `secret_unbound` when no scope binds `placeholder`; `secret_unavailable`
    /// when `placeholder` names a `code_source` not configured in `code_sources`.
    pub(crate) fn bind(
        (run, engine, keys): (&RunIdentity, &EngineContext, &RunKeys),
        settings: Option<&Resolved>,
        placeholder: &str,
        sources: &CodeSources,
    ) -> Result<Self, CallError> {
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

    /// The Secret placeholder name (without `%` delimiters) this binding
    /// resolves, passed to the typing model for pacing without ever exposing
    /// the resolved Secret value (ADR 0092, #1022).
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

/// A header whose value holds a placeholder.
struct Header {
    name: String,
    form: Form,
    bound: Bound,
}

/// How a header's value is built from the placeholder's.
enum Form {
    /// The value after a prefix.
    Value { prefix: String },
    /// HTTP Basic credentials, the value the password (RFC 7617).
    Basic { username: String },
}

/// The JSON body, and the strings of it that hold a placeholder's value.
struct JsonBody {
    body: Value,
    strings: Vec<(String, Bound)>,
}

/// A placeholder bound to a Secret reference.
struct Bound {
    placeholder: String,
    reference: SecretReference,
    domains: Vec<String>,
    layer: Option<SettingsLayer>,
}

impl Placeholders {
    /// The placeholders `params` carries, bound through `settings`, the
    /// page's Session's beneath its Run's, their values resolved later
    /// through the Secrets of `keys` for the Run `run`: none when it
    /// carries none, so nothing more is done for it.
    ///
    /// # Errors
    ///
    /// `secret_unbound` for a placeholder no scope binds;
    /// `header_value_invalid` for a header name, prefix or username holding a
    /// CR, an LF or a NUL; `invalid_params` for a placeholder bound to a TOTP
    /// seed or a code source, whose values are only typed, a header also named
    /// in `headers` or named twice, a username holding a colon, and a JSON
    /// placeholder without a JSON body holding its pointer's parent.
    pub(crate) fn bind(
        (run, keys): (&RunIdentity, &RunKeys),
        settings: Option<&Resolved>,
        params: &PageRequestParams,
    ) -> Result<Option<Self>, CallError> {
        let secret_headers = params.secret_headers.as_ref().filter(|map| !map.is_empty());
        let json_secrets = params.json_secrets.as_ref().filter(|list| !list.is_empty());
        if secret_headers.is_none() && json_secrets.is_none() {
            return Ok(None);
        }
        if let Some(map) = secret_headers {
            check_plain_header_overlap(
                params
                    .headers
                    .iter()
                    .flat_map(|plain| plain.keys().map(String::as_str)),
                map,
            )?;
        }
        let headers = secret_headers
            .map(|map| HeaderPlaceholders::bind((run, keys), settings, map))
            .transpose()?
            .flatten();
        let json = json_secrets
            .map(|strings| json_body(params.post_data.as_deref(), strings, settings))
            .transpose()?;
        Ok(Some(Self {
            run: run.clone(),
            secrets: keys.secrets().clone(),
            headers,
            json,
        }))
    }

    /// Binds `secret_headers` for a route override (`route.continue`,
    /// `route.fallback`, `route.fetch`) through `settings`, rejecting any
    /// header also named in `plain_headers` or named twice.
    pub(crate) fn bind_headers(
        (run, secrets): (&RunIdentity, &RunSecrets),
        settings: Option<&Resolved>,
        plain_headers: Option<&[(String, String)]>,
        secret_headers: &BTreeMap<String, SecretHeader>,
    ) -> Result<Option<Self>, CallError> {
        if secret_headers.is_empty() {
            return Ok(None);
        }
        check_plain_header_overlap(
            plain_headers
                .iter()
                .flat_map(|headers| headers.iter().map(|(name, _)| name.as_str())),
            secret_headers,
        )?;
        let headers =
            HeaderPlaceholders::bind_with_secrets((run, secrets), settings, secret_headers)?;
        Ok(Some(Self {
            run: run.clone(),
            secrets: secrets.clone(),
            headers,
            json: None,
        }))
    }

    /// Checks whether `driver` may send the placeholders' values on a hop to
    /// `url`: refuses with `secret_input_refused` when other code may read
    /// `driver` or when `url` is reached through `tls.accept_invalid_certs`,
    /// then checks [`Self::admit`] for the bound domains.
    pub(crate) fn admit_driver(
        &self,
        driver: &PageDriver,
        url: &str,
        carries_body: bool,
    ) -> Result<(), CallError> {
        let host = host_of(url);
        let body = self.json.as_ref().filter(|_| carries_body);
        let first = self
            .headers
            .as_ref()
            .and_then(HeaderPlaceholders::first_bound)
            .or_else(|| {
                body.into_iter()
                    .flat_map(|json| json.strings.iter().map(|(_, bound)| bound))
                    .next()
            });
        if let Some(bound) = first {
            if driver.access_info().other_code_may_read {
                return Err(secret_input_refused(
                    bound.placeholder.clone(),
                    bound.reference.to_string(),
                    host,
                    SecretInputRefusedReason::OtherCodeMayRead,
                ));
            }
            if is_tls_exception(driver, url, &host) {
                return Err(secret_input_refused(
                    bound.placeholder.clone(),
                    bound.reference.to_string(),
                    host,
                    SecretInputRefusedReason::InvalidCertificateException,
                ));
            }
        }
        self.admit(url, carries_body)
    }

    /// The `(header_name, bound_domains)` pairs of these placeholders, so a
    /// redirect hop of the same network request can drop any custom header
    /// whose bound domains do not include the redirect target's host.
    pub(crate) fn header_domains(&self) -> Vec<(String, Vec<String>)> {
        self.headers
            .as_ref()
            .map(HeaderPlaceholders::header_domains)
            .unwrap_or_default()
    }

    /// Whether the hop to `url` may carry the placeholders' values, before
    /// any other step judges it and before any value resolves;
    /// `carries_body` when the hop sends the request's body, as its first
    /// does and a 307 or a 308 resends it.
    ///
    /// # Errors
    ///
    /// `secret_domain_not_allowed` when the hop's host, its userinfo left
    /// out, is outside the bound domains of a placeholder it would carry.
    /// The hop is then not sent.
    pub(crate) fn admit(&self, url: &str, carries_body: bool) -> Result<(), CallError> {
        if let Some(headers) = &self.headers {
            headers.admit(url)?;
        }
        if let Some(json) = self.json.as_ref().filter(|_| carries_body) {
            let host = host_of(url);
            for (_, bound) in &json.strings {
                if !secrets::allowed(&host, &bound.domains) {
                    return Err(secret_error(&SecretError::DomainNotAllowed {
                        placeholder: bound.placeholder.clone(),
                        reference: bound.reference.clone(),
                        domain: host,
                        domains: bound.domains.clone(),
                    }));
                }
            }
        }
        Ok(())
    }

    /// Adds the placeholders' values to `command`, the hop to `url` that
    /// [`Self::admit`] admitted and the browser sends with `sent`, its own
    /// headers; `carries_body` as there. Each header's value replaces what
    /// the hop carries of that name, and the body, with its strings set,
    /// what it sends.
    ///
    /// # Errors
    ///
    /// The codes of a resolution that fails; `header_value_invalid` for a
    /// value built holding a CR, an LF or a NUL. The hop is then not sent.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the resolutions; a value resolved
    /// stays held by the Run, and `command` may hold part of the values.
    pub(crate) async fn fill(
        &self,
        url: &str,
        carries_body: bool,
        sent: RequestHeaders<'_>,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        if let Some(headers) = &self.headers {
            headers.fill_command(url, sent, command).await?;
        }
        if let Some(json) = self.json.as_ref().filter(|_| carries_body) {
            let host = host_of(url);
            let mut filled = json.body.clone();
            for (pointer, bound) in &json.strings {
                let value = self.resolve(bound, &host).await?;
                set(
                    &mut filled,
                    pointer,
                    Value::String(value.expose_secret().to_owned()),
                );
            }
            let bytes = serde_json::to_vec(&filled)
                .expect("invariant: a JSON value with string leaves serializes");
            command.post_data = Some(data_encoding::BASE64.encode(&bytes));
        }
        Ok(())
    }

    /// The value of `bound`'s reference, for the hop to `host`.
    async fn resolve(&self, bound: &Bound, host: &str) -> Result<SecretString, CallError> {
        let purpose = Purpose {
            placeholder: &bound.placeholder,
            domain: Some(host),
            domains: &bound.domains,
            layer: bound.layer,
            run_id: Some(self.run.id()),
        };
        self.secrets
            .resolve(&bound.reference, &purpose)
            .await
            .map_err(|error| secret_error(&error))
    }
}

/// Builds `secret_input_refused` for `placeholder` / `reference` on `domain`.
pub(crate) fn secret_input_refused(
    placeholder: String,
    reference: String,
    domain: String,
    reason: SecretInputRefusedReason,
) -> CallError {
    let why = match reason {
        SecretInputRefusedReason::InvalidCertificateException => {
            "the host is reached through an invalid-certificate exception, so whoever holds its key may not be the site (ADR 0042)"
        }
        SecretInputRefusedReason::OtherCodeMayRead => {
            "other code may read this browser or page (a Borrowed browser, a shared `cdp_url`, a Lent page, or a page with an open CDP session; ADR 0092)"
        }
        SecretInputRefusedReason::PlainHttp => {
            "the URL is plain `http:` rather than `https:`, so credentials would cross the network in clear (ADR 0092)"
        }
    };
    CallError::new(
        &SECRET_INPUT_REFUSED,
        format!("The Secret `{placeholder}` was not sent to {domain}: {why}."),
        &SecretInputRefusedDetails {
            placeholder,
            reference,
            domain,
            reason,
        },
    )
}

/// Whether `url` on `driver` is an HTTPS/WSS request to a host reached through
/// `tls.accept_invalid_certs` (ADR 0042).
pub(crate) fn is_tls_exception(driver: &PageDriver, url: &str, host: &str) -> bool {
    let Some(relay) = driver.relay() else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    matches!(parsed.scheme(), "https" | "wss") && relay.excepts(&host.to_ascii_lowercase())
}

impl Form {
    /// The header's value with `value` in it.
    fn build(&self, value: &SecretString) -> SecretString {
        match self {
            Self::Value { prefix } => format!("{prefix}{}", value.expose_secret()).into(),
            Self::Basic { username } => format!(
                "Basic {}",
                data_encoding::BASE64
                    .encode(format!("{username}:{}", value.expose_secret()).as_bytes())
            )
            .into(),
        }
    }
}

/// The host of `url`, without its userinfo or port; empty for a URL that
/// has none.
pub(crate) fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Rejects any header named in both `plain_headers` and `secret_headers`
/// (case-insensitively).
fn check_plain_header_overlap<'a>(
    plain_headers: impl IntoIterator<Item = &'a str>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    let plain_names: Vec<&str> = plain_headers.into_iter().collect();
    for name in secret_headers.keys() {
        let also_plain = plain_names
            .iter()
            .any(|other| other.eq_ignore_ascii_case(name));
        if also_plain {
            return Err(invalid(format!(
                "the header `{name}` is named twice: once in `{}` and again in `{}` or `{}`",
                named::parameter("secret_headers"),
                named::parameter("headers"),
                named::parameter("secret_headers"),
            )));
        }
    }
    Ok(())
}

/// The header `name`, whose value `header` builds, its placeholder bound by
/// `bind`.
fn header_of(
    name: &str,
    header: &SecretHeader,
    bind: impl Fn(&str) -> Result<Bound, CallError>,
) -> Result<Header, CallError> {
    let form = match header {
        SecretHeader::Value { prefix, .. } => {
            let prefix = prefix.clone().unwrap_or_default();
            check_header_value(name, &prefix).map_err(|refused| refused.error())?;
            Form::Value { prefix }
        }
        SecretHeader::Basic { username, .. } => {
            check_header_value(name, username).map_err(|refused| refused.error())?;
            if username.contains(':') {
                return Err(invalid(format!(
                    "the username of the header `{name}` holds a colon, which HTTP Basic credentials put between it and the password (RFC 7617)"
                )));
            }
            Form::Basic {
                username: username.clone(),
            }
        }
    };
    Ok(Header {
        name: name.to_owned(),
        form,
        bound: bind(header.placeholder())?,
    })
}

/// The JSON body `post_data`, in Base64, whose `strings` hold placeholders
/// bound through `settings`.
fn json_body(
    post_data: Option<&str>,
    strings: &[JsonSecret],
    settings: Option<&Resolved>,
) -> Result<JsonBody, CallError> {
    let no_json = || {
        invalid(format!(
            "`{}` needs `{}` to hold a JSON body, in Base64",
            named::parameter("json_secrets"),
            named::parameter("post_data"),
        ))
    };
    let bytes = post_data
        .and_then(|post_data| data_encoding::BASE64.decode(post_data.as_bytes()).ok())
        .ok_or_else(no_json)?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| no_json())?;
    let strings = strings
        .iter()
        .map(|string| {
            if !settable(&body, &string.pointer) {
                return Err(invalid(format!(
                    "the JSON Pointer `{}` of `{}` names neither a member of an object nor an element an array holds in the body",
                    string.pointer.escape_debug(),
                    named::parameter("json_secrets"),
                )));
            }
            Ok((string.pointer.clone(), bound(settings, &string.placeholder)?))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(JsonBody { body, strings })
}

/// `pointer` split into its parent's pointer and its last reference
/// token, unescaped (RFC 6901); none for the whole document's.
fn split(pointer: &str) -> Option<(&str, String)> {
    let (parent, token) = pointer.rsplit_once('/')?;
    Some((parent, token.replace("~1", "/").replace("~0", "~")))
}

/// Whether `pointer` names, in `body`, a member of an object, which a
/// string is added as or replaces, or an element an array holds.
fn settable(body: &Value, pointer: &str) -> bool {
    let Some((parent, token)) = split(pointer) else {
        return false;
    };
    match body.pointer(parent) {
        Some(Value::Object(_)) => true,
        Some(Value::Array(elements)) => index(&token).is_some_and(|at| at < elements.len()),
        _ => false,
    }
}

/// An array index token: digits, without a leading zero but for `0`.
fn index(token: &str) -> Option<usize> {
    let digits = !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit());
    (digits && (token == "0" || !token.starts_with('0')))
        .then(|| token.parse().ok())
        .flatten()
}

/// Sets `value` at `pointer` in `body`, which [`settable`] checked.
fn set(body: &mut Value, pointer: &str, value: Value) {
    let (parent, token) = split(pointer).expect("invariant: the pointer was checked settable");
    match body.pointer_mut(parent) {
        Some(Value::Object(members)) => {
            members.insert(token, value);
        }
        Some(Value::Array(elements)) => {
            let at = index(&token).expect("invariant: the pointer was checked settable");
            elements[at] = value;
        }
        _ => unreachable!("invariant: the pointer was checked settable"),
    }
}

/// The binding `settings` give `placeholder`.
///
/// # Errors
///
/// `secret_unbound` when no scope binds it, and `invalid_params` when it
/// is bound to a TOTP seed or a code source, whose values are only typed.
fn bound(settings: Option<&Resolved>, placeholder: &str) -> Result<Bound, CallError> {
    let Some(settings) = settings else {
        return Err(secret_error(&SecretError::Unbound {
            placeholder: placeholder.to_owned(),
            bound: Vec::new(),
        }));
    };
    let binding = secrets::binding(settings, placeholder).map_err(|error| secret_error(&error))?;
    match binding.source {
        PlaceholderSource::Reference {
            reference,
            totp: false,
            ..
        } => Ok(Bound {
            placeholder: placeholder.to_owned(),
            reference,
            domains: binding.domains,
            layer: settings
                .effective(&SECRETS_PLACEHOLDERS)
                .map(|effective| effective.layer),
        }),
        PlaceholderSource::Reference { totp: true, .. } | PlaceholderSource::CodeSource(_) => {
            Err(invalid(format!(
                "the Secret placeholder `{placeholder}` is bound to a TOTP seed or a code source, whose values are only typed, never sent in a header or a JSON body"
            )))
        }
    }
}

/// `invalid_params`, saying `message`.
fn invalid(message: String) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, message)
}

#[cfg(test)]
mod tests;
