//! Bound Secret placeholders (`secret_headers` and `json_secrets`) for a
//! served page's `page.request` on HTTP, `light_browser`, `discovered_api`,
//! and `browser_fetch` tiers (ADRs 0033, 0042, 0092 and 0104; spec #565,
//! ticket #689).
//!
//! Placeholders bind once when `page.request` starts against the Label's
//! settings layered beneath the Run's (`Label > Run`), enforce access guards
//! (`other_code_may_read` and `tls.accept_invalid_certs`) and bound domains on
//! every hop before any value resolves or any network I/O leaves (matching
//! browser-tier `page.request` semantics where an unbound redirect fails with
//! `secret_domain_not_allowed`), and apply resolved values only onto a per-hop
//! wire clone so redirect state never holds plaintext Secrets.

use std::collections::BTreeMap;

use bytes::Bytes;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::secrets::{self, Purpose, RunSecrets, SecretError, secret_error};
use goodfetch_engine::settings::{Resolved, SettingsError, Values};
use goodfetch_engine::{CallError, named};
use goodfetch_page::{BrowserRun, HeaderPlaceholders};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::{JsonSecret, PageRequestParams, SecretHeader};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::SecretInputRefusedReason;
use goodfetch_protocol::secrets::placeholders::{PlaceholderSource, SECRETS_PLACEHOLDERS};
use goodfetch_protocol::settings::{
    SETTING_INVALID, SETTING_LOCKED, SETTING_NOT_APPLICABLE, SETTING_UNKNOWN,
    SettingInvalidDetails, SettingLockedDetails, SettingNotApplicableDetails,
    SettingUnknownDetails, SettingsLayer,
};
use secrecy::ExposeSecret as _;
use serde_json::Value;
use url::Url;

use super::super::http_tier::SecretHopAccess;
use crate::driver::Hop;

/// Converts a `Resolved::beneath` [`SettingsError`] into its typed
/// [`CallError`] without panicking if Label settings violate an Operator lock
/// or authority rule at runtime (ADR 0067).
pub(in crate::tiers) fn label_settings_error(error: SettingsError) -> CallError {
    let message = error.to_string();
    match error {
        SettingsError::Locked {
            key,
            layer,
            limit,
            fix,
        } => CallError::new(
            &SETTING_LOCKED,
            message,
            &SettingLockedDetails {
                key,
                layer,
                limit,
                fix,
            },
        ),
        SettingsError::Invalid { key, layer, reason } => CallError::new(
            &SETTING_INVALID,
            message,
            &SettingInvalidDetails {
                key,
                layer,
                reason,
                limit: None,
                fix: None,
            },
        ),
        SettingsError::NotApplicable { key, layer, fix } => CallError::new(
            &SETTING_NOT_APPLICABLE,
            message,
            &SettingNotApplicableDetails { key, layer, fix },
        ),
        SettingsError::Unknown {
            key,
            layer,
            closest,
        } => CallError::new(
            &SETTING_UNKNOWN,
            message,
            &SettingUnknownDetails {
                key,
                layer,
                closest,
            },
        ),
        other => CallError::new(
            &SETTING_INVALID,
            message,
            &SettingInvalidDetails {
                key: SECRETS_PLACEHOLDERS.name.to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: other.to_string(),
                limit: None,
                fix: None,
            },
        ),
    }
}

/// Extracts `(header_name, placeholder, reference)` metadata in deterministic
/// `BTreeMap` order for headers already validated by [`HeaderPlaceholders::bind`].
pub(in crate::tiers) fn bound_headers_meta(
    settings: Option<&Resolved>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Vec<(String, String, SecretReference)> {
    let Some(settings) = settings else {
        return Vec::new();
    };
    secret_headers
        .iter()
        .filter_map(|(name, header)| {
            let binding = secrets::binding(settings, header.placeholder()).ok()?;
            match binding.source {
                PlaceholderSource::Reference { reference, .. } => {
                    Some((name.clone(), header.placeholder().to_owned(), reference))
                }
                PlaceholderSource::CodeSource(_) => None,
            }
        })
        .collect()
}

/// Enforces ADR 0092 (`other_code_may_read`) and ADR 0042
/// (`tls.accept_invalid_certs`) before any Secret resolves or any hop leaves.
pub(in crate::tiers) fn check_secret_hop_access(
    first: Option<(&str, &SecretReference)>,
    url: &Url,
    access: SecretHopAccess,
) -> Result<(), CallError> {
    let Some((placeholder, reference)) = first else {
        return Ok(());
    };
    let domain = url.host_str().unwrap_or_default().to_owned();
    if access.other_code_may_read {
        return Err(secret_error(&SecretError::InputRefused {
            placeholder: placeholder.to_owned(),
            reference: reference.clone(),
            domain,
            reason: SecretInputRefusedReason::OtherCodeMayRead,
        }));
    }
    if access.tls_exception {
        return Err(secret_error(&SecretError::InputRefused {
            placeholder: placeholder.to_owned(),
            reference: reference.clone(),
            domain,
            reason: SecretInputRefusedReason::InvalidCertificateException,
        }));
    }
    Ok(())
}

/// Bound `secret_headers` and `json_secrets` for one `page.request` call.
pub(super) struct RequestSecrets {
    headers: Option<HeaderPlaceholders>,
    first_header: Option<(String, SecretReference)>,
    json: Option<JsonBodySecrets>,
    run: RunIdentity,
    secrets: RunSecrets,
}

struct JsonBodySecrets {
    body: Value,
    strings: Vec<(String, BoundJsonSecret)>,
}

struct BoundJsonSecret {
    placeholder: String,
    reference: SecretReference,
    domains: Vec<String>,
    layer: Option<SettingsLayer>,
}

impl RequestSecrets {
    /// Binds `params.secret_headers` and `params.json_secrets` against
    /// `label_settings` layered over `run`'s settings; returns `Ok(None)` when
    /// `params` carries neither.
    ///
    /// # Errors
    ///
    /// `setting_locked` / `setting_invalid` when `label_settings` violates the
    /// Run's resolved locks; `invalid_params` for header overlap with
    /// `params.headers`, duplicate case-insensitive secret headers, invalid
    /// Basic username, TOTP/code source bindings, or invalid/overlapping
    /// `json_secrets` JSON body / pointers; `header_value_invalid` for header
    /// names/prefixes/usernames containing CR, LF or NUL; `secret_unbound` for
    /// an unbound placeholder.
    pub(super) fn bind(
        run: &BrowserRun,
        label_settings: &Values,
        params: &PageRequestParams,
        decoded_body: Option<&Bytes>,
    ) -> Result<Option<Self>, CallError> {
        let secret_headers = params.secret_headers.as_ref().filter(|m| !m.is_empty());
        let json_secrets = params.json_secrets.as_ref().filter(|l| !l.is_empty());
        if secret_headers.is_none() && json_secrets.is_none() {
            return Ok(None);
        }
        let effective = run
            .identity
            .settings()
            .map(|settings| settings.resolved().beneath(label_settings))
            .transpose()
            .map_err(label_settings_error)?;
        let (headers, first_header) = if let Some(map) = secret_headers {
            reject_header_overlap(params.headers.as_ref(), map)?;
            let bound =
                HeaderPlaceholders::bind((&run.identity, &run.keys), effective.as_ref(), map)?;
            let first = bound_headers_meta(effective.as_ref(), map)
                .into_iter()
                .next()
                .map(|(_, placeholder, reference)| (placeholder, reference));
            (bound, first)
        } else {
            (None, None)
        };
        let json = json_secrets
            .map(|strings| bind_json_body(decoded_body, strings, effective.as_ref()))
            .transpose()?;
        Ok(Some(Self {
            headers,
            first_header,
            json,
            run: run.identity.clone(),
            secrets: run.keys.secrets().clone(),
        }))
    }

    /// Checks whether a hop to `url` may carry every surviving Secret
    /// placeholder before any value resolves or any network I/O leaves:
    /// refuses Borrowed browsers (`other_code_may_read`, ADR 0092) and
    /// `tls.accept_invalid_certs` hosts (ADR 0042) with
    /// `secret_input_refused`, then checks bound domains with
    /// `secret_domain_not_allowed` on every hop (matching browser-tier
    /// `page.request` semantics).
    ///
    /// # Errors
    ///
    /// `secret_input_refused` when `access` refuses the hop for any surviving
    /// Secret placeholder; `secret_domain_not_allowed` when `url`'s host is
    /// outside any surviving placeholder's bound domains.
    pub(super) fn admit_for_hop(
        &self,
        url: &Url,
        carries_body: bool,
        access: SecretHopAccess,
    ) -> Result<(), CallError> {
        let first = self
            .first_header
            .as_ref()
            .map(|(placeholder, reference)| (placeholder.as_str(), reference))
            .or_else(|| {
                self.json
                    .as_ref()
                    .filter(|_| carries_body)
                    .and_then(|json| json.strings.first())
                    .map(|(_, bound)| (bound.placeholder.as_str(), &bound.reference))
            });
        check_secret_hop_access(first, url, access)?;
        if let Some(headers) = &self.headers {
            headers.admit(url.as_str())?;
        }
        if carries_body && let Some(json) = &self.json {
            let host = url.host_str().unwrap_or_default();
            for (_, bound) in &json.strings {
                if !secrets::allowed(host, &bound.domains) {
                    return Err(secret_error(&SecretError::DomainNotAllowed {
                        placeholder: bound.placeholder.clone(),
                        reference: bound.reference.clone(),
                        domain: host.to_owned(),
                        domains: bound.domains.clone(),
                    }));
                }
            }
        }
        Ok(())
    }

    /// Resolves and injects surviving Secret headers and JSON body strings
    /// into `hop`, a per-hop wire clone. Strips any caller-provided
    /// `Content-Length` header when rewriting `hop.body` for `json_secrets`
    /// so the HTTP driver frames the rewritten byte length.
    ///
    /// # Errors
    ///
    /// Secret resolution failures (`secret_unavailable`, etc.),
    /// `header_value_invalid`, or `invalid_params` if a JSON pointer cannot be
    /// applied.
    pub(super) async fn apply_to_hop(&self, hop: &mut Hop) -> Result<(), CallError> {
        if let Some(headers) = &self.headers {
            let mut pairs = std::mem::take(&mut hop.headers).into_pairs();
            headers
                .apply_to_headers(hop.url.as_str(), &mut pairs)
                .await?;
            hop.headers = crate::headers::Headers::from_pairs(pairs);
        }
        if hop.body.is_some()
            && let Some(json) = &self.json
        {
            let host = hop.url.host_str().unwrap_or_default();
            let mut filled = json.body.clone();
            for (pointer, bound) in &json.strings {
                let purpose = Purpose {
                    placeholder: &bound.placeholder,
                    domain: Some(host),
                    domains: &bound.domains,
                    layer: bound.layer,
                    run_id: Some(self.run.id()),
                };
                let value = self
                    .secrets
                    .resolve(&bound.reference, &purpose)
                    .await
                    .map_err(|error| secret_error(&error))?;
                set_pointer(
                    &mut filled,
                    pointer,
                    Value::String(value.expose_secret().to_owned()),
                )?;
            }
            let bytes = serde_json::to_vec(&filled).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("serializing `json_secrets` body failed: {error}"),
                )
            })?;
            hop.headers
                .retain(|name, _| !name.eq_ignore_ascii_case("content-length"));
            hop.body = Some(Bytes::from(bytes));
        }
        Ok(())
    }
}

fn reject_header_overlap(
    plain: Option<&BTreeMap<String, String>>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    let Some(plain) = plain else {
        return Ok(());
    };
    let conflict = secret_headers
        .keys()
        .find(|secret| plain.keys().any(|p| p.eq_ignore_ascii_case(secret)));
    match conflict {
        Some(name) => Err(invalid(format!(
            "the header `{name}` is named twice: once in `{}` and again in `{}` or `{}`",
            named::parameter("secret_headers"),
            named::parameter("headers"),
            named::parameter("secret_headers"),
        ))),
        None => Ok(()),
    }
}

fn bind_json_body(
    decoded_body: Option<&Bytes>,
    strings: &[JsonSecret],
    settings: Option<&Resolved>,
) -> Result<JsonBodySecrets, CallError> {
    let no_json = || {
        invalid(format!(
            "`{}` needs `{}` to hold a JSON body, in Base64",
            named::parameter("json_secrets"),
            named::parameter("post_data"),
        ))
    };
    let bytes = decoded_body.ok_or_else(no_json)?;
    let body: Value = serde_json::from_slice(bytes).map_err(|_| no_json())?;
    let mut seen_tokens: Vec<Vec<String>> = Vec::with_capacity(strings.len());
    let mut bound_strings = Vec::with_capacity(strings.len());
    for entry in strings {
        let Some(tokens) = pointer_tokens(&entry.pointer) else {
            return Err(invalid_pointer(&entry.pointer));
        };
        if !settable(&body, &entry.pointer) {
            return Err(invalid_pointer(&entry.pointer));
        }
        if seen_tokens
            .iter()
            .any(|prev| prev.starts_with(&tokens) || tokens.starts_with(prev))
        {
            return Err(invalid(format!(
                "the JSON Pointer `{}` of `{}` overlaps another pointer in `{}`",
                entry.pointer.escape_debug(),
                named::parameter("json_secrets"),
                named::parameter("json_secrets"),
            )));
        }
        seen_tokens.push(tokens);
        bound_strings.push((
            entry.pointer.clone(),
            bind_json_placeholder(settings, &entry.placeholder)?,
        ));
    }
    Ok(JsonBodySecrets {
        body,
        strings: bound_strings,
    })
}

fn bind_json_placeholder(
    settings: Option<&Resolved>,
    placeholder: &str,
) -> Result<BoundJsonSecret, CallError> {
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
        } => Ok(BoundJsonSecret {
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

fn pointer_tokens(pointer: &str) -> Option<Vec<String>> {
    let rest = pointer.strip_prefix('/')?;
    Some(
        rest.split('/')
            .map(|token| token.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

fn split_pointer(pointer: &str) -> Option<(&str, String)> {
    if !pointer.starts_with('/') {
        return None;
    }
    let (parent, token) = pointer.rsplit_once('/')?;
    Some((parent, token.replace("~1", "/").replace("~0", "~")))
}

fn settable(body: &Value, pointer: &str) -> bool {
    let Some((parent, token)) = split_pointer(pointer) else {
        return false;
    };
    match body.pointer(parent) {
        Some(Value::Object(_)) => true,
        Some(Value::Array(elements)) => array_index(&token).is_some_and(|at| at < elements.len()),
        _ => false,
    }
}

fn array_index(token: &str) -> Option<usize> {
    let digits = !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit());
    (digits && (token == "0" || !token.starts_with('0')))
        .then(|| token.parse().ok())
        .flatten()
}

fn set_pointer(body: &mut Value, pointer: &str, value: Value) -> Result<(), CallError> {
    let (parent, token) = split_pointer(pointer).ok_or_else(|| invalid_pointer(pointer))?;
    match body.pointer_mut(parent) {
        Some(Value::Object(members)) => {
            members.insert(token, value);
            Ok(())
        }
        Some(Value::Array(elements)) => {
            let at = array_index(&token)
                .filter(|at| *at < elements.len())
                .ok_or_else(|| invalid_pointer(pointer))?;
            elements[at] = value;
            Ok(())
        }
        _ => Err(invalid_pointer(pointer)),
    }
}

fn invalid_pointer(pointer: &str) -> CallError {
    invalid(format!(
        "the JSON Pointer `{}` of `{}` names neither a member of an object nor an element an array holds in the body",
        pointer.escape_debug(),
        named::parameter("json_secrets"),
    ))
}

fn invalid(message: String) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, message)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;

    use bytes::Bytes;
    use goodfetch_engine::settings::Values;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::PageId;
    use goodfetch_protocol::page::request::{JsonSecret, PageRequestParams, SecretHeader};
    use goodfetch_protocol::secrets::SecretInputRefusedReason;
    use goodfetch_protocol::settings::SettingsLayer;
    use rstest::rstest;
    use serde_json::{Value, json};
    use url::Url;

    use super::RequestSecrets;
    use crate::driver::Hop;
    use crate::tiers::http_tier::SecretHopAccess;
    use crate::tiers::tests::LiveRun;

    fn run_secret_settings() -> Value {
        json!({
            "secrets": {
                "placeholders": {
                    "api_token": { "reference": "env:API_TOKEN", "domains": ["example.com"] },
                    "shared_token": { "reference": "env:SHARED_TOKEN", "domains": ["example.com"] },
                    "otp_seed": { "reference": "env:OTP_SEED", "domains": ["example.com"], "totp": true },
                }
            }
        })
    }

    fn label_values(placeholders: &Value) -> Values {
        let map = json!({ "secrets": { "placeholders": placeholders } })
            .as_object()
            .cloned()
            .unwrap();
        Values::read(SettingsLayer::Run, &map, Product::Foxhound).unwrap()
    }

    fn base_params() -> PageRequestParams {
        PageRequestParams {
            page_id: PageId("p1".to_owned()),
            url: "https://example.com/api".to_owned(),
            method: None,
            headers: None,
            post_data: None,
            secret_headers: None,
            json_secrets: None,
            max_redirects: None,
        }
    }

    fn bearer(placeholder: &str) -> BTreeMap<String, SecretHeader> {
        BTreeMap::from([(
            "Authorization".to_owned(),
            SecretHeader::Value {
                placeholder: placeholder.to_owned(),
                prefix: Some("Bearer ".to_owned()),
            },
        )])
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn bind_returns_none_when_no_secret_parameters_are_present() {
        let live = LiveRun::start_with(Some(run_secret_settings())).await;
        let bound = RequestSecrets::bind(&live.browser, &Values::default(), &base_params(), None)
            .expect("binding without secrets succeeds");
        assert!(bound.is_none());
        drop(bound);
        live.finish().await;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn bind_refuses_plain_and_secret_header_overlap_case_insensitively() {
        let live = LiveRun::start_with(Some(run_secret_settings())).await;
        let mut params = base_params();
        params.headers = Some(BTreeMap::from([
            ("authorization".to_owned(), "plain".to_owned()),
            ("x-other".to_owned(), "ok".to_owned()),
        ]));
        params.secret_headers = Some(bearer("api_token"));

        let err = RequestSecrets::bind(&live.browser, &Values::default(), &params, None)
            .err()
            .expect("case-insensitive overlap must fail");
        assert_eq!(err.code(), "invalid_params");

        params.headers = Some(BTreeMap::from([("x-other".to_owned(), "ok".to_owned())]));
        let bound = RequestSecrets::bind(&live.browser, &Values::default(), &params, None)
            .expect("disjoint plain and secret headers must bind");
        assert!(bound.is_some());
        drop(bound);
        live.finish().await;
    }

    #[rstest]
    #[case::missing_body(None, &[("/token", "api_token")])]
    #[case::non_json_body(Some(&b"not-json"[..]), &[("/token", "api_token")])]
    #[case::out_of_bounds_array_index(
        Some(&br#"{"items":["a"]}"#[..]),
        &[("/items/5", "api_token")],
    )]
    #[case::totp_placeholder(
        Some(&br#"{"items":["a"]}"#[..]),
        &[("/items/0", "otp_seed")],
    )]
    #[case::overlapping_ancestor_then_descendant(
        Some(&br#"{"a":{"b":"old"}}"#[..]),
        &[("/a", "api_token"), ("/a/b", "api_token")],
    )]
    #[case::overlapping_descendant_then_ancestor(
        Some(&br#"{"a":{"b":"old"}}"#[..]),
        &[("/a/b", "api_token"), ("/a", "api_token")],
    )]
    #[case::overlapping_array_ancestor_then_element(
        Some(&br#"{"a":[1]}"#[..]),
        &[("/a", "api_token"), ("/a/0", "api_token")],
    )]
    #[case::duplicate_pointer(
        Some(&br#"{"a":"old"}"#[..]),
        &[("/a", "api_token"), ("/a", "shared_token")],
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn bind_refuses_invalid_or_overlapping_json_secrets(
        #[case] raw_body: Option<&[u8]>,
        #[case] pointers: &[(&str, &str)],
    ) {
        let live = LiveRun::start_with(Some(run_secret_settings())).await;
        let body = raw_body.map(Bytes::copy_from_slice);
        let mut params = base_params();
        params.json_secrets = Some(
            pointers
                .iter()
                .map(|(pointer, placeholder)| JsonSecret {
                    pointer: (*pointer).to_owned(),
                    placeholder: (*placeholder).to_owned(),
                })
                .collect(),
        );

        let err = RequestSecrets::bind(&live.browser, &Values::default(), &params, body.as_ref())
            .err()
            .expect("invalid or overlapping json_secrets must fail with invalid_params");
        assert_eq!(err.code(), "invalid_params");
        live.finish().await;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn bind_returns_setting_locked_instead_of_panicking_when_operator_locks_placeholders() {
        let policy = "version = \"0.1\"\n[lock.secrets]\nplaceholders = {}\n";
        let live =
            LiveRun::start_with_env_and_policy(Some(json!({})), BTreeMap::new(), Some(policy))
                .await;
        let label = label_values(&json!({
            "api_token": { "reference": "env:API_TOKEN", "domains": ["example.com"] },
        }));
        let mut params = base_params();
        params.secret_headers = Some(bearer("api_token"));

        let err = RequestSecrets::bind(&live.browser, &label, &params, None)
            .err()
            .expect("Operator-locked secrets.placeholders must return setting_locked");
        assert_eq!(err.code(), "setting_locked");
        live.finish().await;
    }

    #[rstest]
    #[case::other_code_may_read(
        SecretHopAccess { other_code_may_read: true, tls_exception: false },
        SecretInputRefusedReason::OtherCodeMayRead,
    )]
    #[case::invalid_certificate_exception(
        SecretHopAccess { other_code_may_read: false, tls_exception: true },
        SecretInputRefusedReason::InvalidCertificateException,
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn admit_for_hop_refuses_access_guards_with_secret_input_refused(
        #[case] access: SecretHopAccess,
        #[case] expected_reason: SecretInputRefusedReason,
    ) {
        let live = LiveRun::start_with(Some(run_secret_settings())).await;
        let mut params = base_params();
        params.secret_headers = Some(bearer("api_token"));
        let bound = RequestSecrets::bind(&live.browser, &Values::default(), &params, None)
            .expect("bind succeeds")
            .expect("secrets present");

        let url = Url::parse("https://example.com/api").unwrap();
        let err = bound
            .admit_for_hop(&url, false, access)
            .expect_err("access guard must refuse with secret_input_refused");
        assert_eq!(err.code(), "secret_input_refused");
        assert_eq!(
            err.details().unwrap()["reason"],
            serde_json::to_value(expected_reason).unwrap()
        );
        assert_eq!(err.details().unwrap()["placeholder"], json!("api_token"));
        assert_eq!(err.details().unwrap()["domain"], json!("example.com"));
        drop(bound);
        live.finish().await;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn admit_for_hop_checks_authorization_and_json_domains_on_every_hop() {
        let live = LiveRun::start_with(Some(run_secret_settings())).await;
        let bound_url = Url::parse("https://sub.example.com/ok").unwrap();
        let unbound_url = Url::parse("https://elsewhere.test/leak").unwrap();
        let open = SecretHopAccess::default();

        // Authorization secret header must fail `secret_domain_not_allowed` on
        // an unbound host rather than being silently dropped.
        let mut auth_params = base_params();
        auth_params.secret_headers = Some(bearer("api_token"));
        let auth_secrets =
            RequestSecrets::bind(&live.browser, &Values::default(), &auth_params, None)
                .unwrap()
                .unwrap();
        auth_secrets
            .admit_for_hop(&bound_url, false, open)
            .expect("bound subdomain admitted");
        let auth_err = auth_secrets
            .admit_for_hop(&unbound_url, false, open)
            .expect_err("unbound host must fail with secret_domain_not_allowed");
        assert_eq!(auth_err.code(), "secret_domain_not_allowed");

        // JSON secret checks domains when `carries_body` is true, and admits
        // when the body was dropped (e.g. 302 POST -> GET).
        let body = Bytes::from_static(br#"{"token":"placeholder"}"#);
        let mut json_params = base_params();
        json_params.json_secrets = Some(vec![JsonSecret {
            pointer: "/token".to_owned(),
            placeholder: "api_token".to_owned(),
        }]);
        let json_secrets =
            RequestSecrets::bind(&live.browser, &Values::default(), &json_params, Some(&body))
                .unwrap()
                .unwrap();
        let json_err = json_secrets
            .admit_for_hop(&unbound_url, true, open)
            .expect_err("unbound host carrying JSON secret body must fail");
        assert_eq!(json_err.code(), "secret_domain_not_allowed");
        json_secrets
            .admit_for_hop(&unbound_url, false, open)
            .expect("dropped body carries no JSON secret and is admitted");
        drop((json_secrets, auth_secrets));
        live.finish().await;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun fixture"
    )]
    #[tokio::test]
    async fn apply_to_hop_resolves_label_overrides_escaped_json_pointers_and_strips_content_length()
    {
        let env = BTreeMap::from([
            (OsString::from("API_TOKEN"), OsString::from("run-secret")),
            (
                OsString::from("LABEL_TOKEN"),
                OsString::from("label-secret-value-longer"),
            ),
            (
                OsString::from("SHARED_TOKEN"),
                OsString::from("shared-secret"),
            ),
        ]);
        let live = LiveRun::start_with_env_and_policy(Some(run_secret_settings()), env, None).await;
        let label = label_values(&json!({
            "api_token": { "reference": "env:LABEL_TOKEN", "domains": ["example.com"] },
        }));
        let body = Bytes::from_static(br#"{"items":["a"],"nested":{"a/b~c":"old"}}"#);
        let mut params = base_params();
        params.secret_headers = Some(BTreeMap::from([
            (
                "Authorization".to_owned(),
                SecretHeader::Value {
                    placeholder: "api_token".to_owned(),
                    prefix: Some("Bearer ".to_owned()),
                },
            ),
            (
                "X-Shared".to_owned(),
                SecretHeader::Value {
                    placeholder: "shared_token".to_owned(),
                    prefix: None,
                },
            ),
        ]));
        params.json_secrets = Some(vec![
            JsonSecret {
                pointer: "/items/0".to_owned(),
                placeholder: "api_token".to_owned(),
            },
            JsonSecret {
                pointer: "/nested/a~1b~0c".to_owned(),
                placeholder: "shared_token".to_owned(),
            },
        ]);

        let bound = RequestSecrets::bind(&live.browser, &label, &params, Some(&body))
            .expect("valid binding succeeds")
            .expect("secrets present");

        let mut hop = Hop {
            url: Url::parse("https://example.com/api").unwrap(),
            method: http::Method::POST,
            read: false,
            headers: crate::headers::Headers::from_pairs(vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Content-Length".to_owned(), body.len().to_string()),
            ]),
            body: Some(body),
        };
        bound
            .apply_to_hop(&mut hop)
            .await
            .expect("apply_to_hop resolves headers and JSON pointers");

        assert_eq!(
            hop.headers.get("authorization"),
            Some("Bearer label-secret-value-longer"),
            "Label binding must override Run binding"
        );
        assert_eq!(
            hop.headers.get("x-shared"),
            Some("shared-secret"),
            "sibling Run binding must be inherited"
        );
        assert!(
            !hop.headers.contains("content-length"),
            "stale Content-Length must be stripped when json_secrets rewrites body"
        );
        let parsed: Value = serde_json::from_slice(hop.body.as_ref().unwrap()).unwrap();
        assert_eq!(parsed["items"][0], json!("label-secret-value-longer"));
        assert_eq!(parsed["nested"]["a/b~c"], json!("shared-secret"));
        drop(bound);
        live.finish().await;
    }
}
