//! Bound Secret placeholders (`secret_headers` and `json_secrets`) for a
//! served page's `page.request` on HTTP and light-browser tiers (ADRs 0033,
//! 0092, 0104 and 0118; spec #565, ticket #689).
//!
//! Placeholders bind once when `page.request` starts against the Label's
//! settings layered beneath the Run's (`Label > Run`), check bound domains on
//! every hop before any value resolves or any network I/O leaves, drop
//! `Authorization` after a cross-origin redirect, and apply resolved values
//! only onto a per-hop wire clone so the redirect state never holds plaintext
//! Secrets.

use std::collections::BTreeMap;

use bytes::Bytes;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::secrets::{self, Purpose, RunSecrets, SecretError, secret_error};
use goodfetch_engine::settings::{Resolved, Values};
use goodfetch_engine::{CallError, named};
use goodfetch_page::{BrowserRun, HeaderPlaceholders};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::{JsonSecret, PageRequestParams, SecretHeader};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::placeholders::{PlaceholderSource, SECRETS_PLACEHOLDERS};
use goodfetch_protocol::settings::SettingsLayer;
use secrecy::ExposeSecret as _;
use serde_json::Value;
use url::Url;

use crate::driver::Hop;

/// Bound `secret_headers` and `json_secrets` for one `page.request` call.
pub(super) struct RequestSecrets {
    headers: Option<HeaderPlaceholders>,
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
    /// `invalid_params` for header overlap with `params.headers`, duplicate
    /// case-insensitive secret headers, invalid Basic username, TOTP/code
    /// source bindings, or invalid `json_secrets` JSON body / pointers;
    /// `header_value_invalid` for header names/prefixes/usernames containing
    /// CR, LF or NUL; `secret_unbound` for an unbound placeholder.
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
        let effective = run.identity.settings().map(|settings| {
            settings
                .resolved()
                .beneath(label_settings)
                .expect("invariant: Label settings were validated at crawl start")
        });
        let headers = if let Some(map) = secret_headers {
            reject_header_overlap(params.headers.as_ref(), map)?;
            HeaderPlaceholders::bind((&run.identity, &run.keys), effective.as_ref(), map)?
        } else {
            None
        };
        let json = json_secrets
            .map(|strings| bind_json_body(decoded_body, strings, effective.as_ref()))
            .transpose()?;
        Ok(Some(Self {
            headers,
            json,
            run: run.identity.clone(),
            secrets: run.keys.secrets().clone(),
        }))
    }

    /// Checks whether a hop to `url` may carry every surviving Secret
    /// placeholder before any value resolves or any network I/O leaves.
    ///
    /// # Errors
    ///
    /// `secret_domain_not_allowed` when `url`'s host is outside any surviving
    /// placeholder's bound domains.
    pub(super) fn admit_for_hop(
        &self,
        url: &Url,
        drop_authorization: bool,
        carries_body: bool,
    ) -> Result<(), CallError> {
        if let Some(headers) = &self.headers {
            headers.admit_for_hop(url.as_str(), drop_authorization)?;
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
    /// into `hop`, a per-hop wire clone.
    ///
    /// # Errors
    ///
    /// Secret resolution failures (`secret_unavailable`, etc.) or
    /// `header_value_invalid`.
    pub(super) async fn apply_to_hop(
        &self,
        hop: &mut Hop,
        drop_authorization: bool,
    ) -> Result<(), CallError> {
        if let Some(headers) = &self.headers {
            let mut pairs = std::mem::take(&mut hop.headers).into_pairs();
            headers
                .apply_to_headers_for_hop(hop.url.as_str(), drop_authorization, &mut pairs)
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
                );
            }
            let bytes = serde_json::to_vec(&filled)
                .expect("invariant: a JSON value with string leaves serializes");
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
    let bound_strings = strings
        .iter()
        .map(|entry| {
            if !settable(&body, &entry.pointer) {
                return Err(invalid(format!(
                    "the JSON Pointer `{}` of `{}` names neither a member of an object nor an element an array holds in the body",
                    entry.pointer.escape_debug(),
                    named::parameter("json_secrets"),
                )));
            }
            Ok((
                entry.pointer.clone(),
                bind_json_placeholder(settings, &entry.placeholder)?,
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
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

fn split_pointer(pointer: &str) -> Option<(&str, String)> {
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

fn set_pointer(body: &mut Value, pointer: &str, value: Value) {
    let (parent, token) =
        split_pointer(pointer).expect("invariant: the pointer was checked settable");
    match body.pointer_mut(parent) {
        Some(Value::Object(members)) => {
            members.insert(token, value);
        }
        Some(Value::Array(elements)) => {
            let at = array_index(&token).expect("invariant: the pointer was checked settable");
            elements[at] = value;
        }
        _ => unreachable!("invariant: the pointer was checked settable"),
    }
}

fn invalid(message: String) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, message)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::request::{JsonSecret, SecretHeader};
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Value, json};

    use super::{bind_json_body, reject_header_overlap, set_pointer};

    fn resolved_secrets(placeholders: &Value) -> goodfetch_engine::settings::Resolved {
        let map = json!({ "secrets": { "placeholders": placeholders } })
            .as_object()
            .cloned()
            .unwrap();
        let layers = Layers {
            run: Values::read(SettingsLayer::Run, &map, Product::Foxhound).unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap()
    }

    #[test]
    fn plain_and_secret_header_overlap_is_refused_case_insensitively() {
        let secret_headers = BTreeMap::from([(
            "Authorization".to_owned(),
            SecretHeader::Value {
                placeholder: "api_token".to_owned(),
                prefix: Some("Bearer ".to_owned()),
            },
        )]);

        let overlapping = BTreeMap::from([
            ("authorization".to_owned(), "plain".to_owned()),
            ("x-other".to_owned(), "ok".to_owned()),
        ]);
        let err = reject_header_overlap(Some(&overlapping), &secret_headers)
            .expect_err("case-insensitive overlap must fail");
        assert_eq!(err.code(), "invalid_params");

        let disjoint = BTreeMap::from([("x-other".to_owned(), "ok".to_owned())]);
        reject_header_overlap(Some(&disjoint), &secret_headers)
            .expect("disjoint headers must pass");
        reject_header_overlap(None, &secret_headers).expect("absent plain headers must pass");
    }

    #[test]
    fn json_secret_binding_checks_body_pointers_and_totp_and_sets_nested_paths() {
        let settings = resolved_secrets(&json!({
            "api_token": { "reference": "env:API_TOKEN", "domains": ["example.com"] },
            "otp_seed": { "reference": "env:OTP_SEED", "domains": ["example.com"], "totp": true },
        }));

        // Missing or non-JSON body fails with invalid_params.
        let no_body = bind_json_body(
            None,
            &[JsonSecret {
                pointer: "/token".to_owned(),
                placeholder: "api_token".to_owned(),
            }],
            Some(&settings),
        )
        .err()
        .expect("missing body must fail");
        assert_eq!(no_body.code(), "invalid_params");

        // Out-of-bounds array pointer fails with invalid_params.
        let body = Bytes::from_static(br#"{"items":["a"],"nested":{"a/b~c":"old"}}"#);
        let bad_ptr = bind_json_body(
            Some(&body),
            &[JsonSecret {
                pointer: "/items/5".to_owned(),
                placeholder: "api_token".to_owned(),
            }],
            Some(&settings),
        )
        .err()
        .expect("out-of-bounds array index must fail");
        assert_eq!(bad_ptr.code(), "invalid_params");

        // TOTP placeholder cannot be sent in a JSON body.
        let totp_err = bind_json_body(
            Some(&body),
            &[JsonSecret {
                pointer: "/items/0".to_owned(),
                placeholder: "otp_seed".to_owned(),
            }],
            Some(&settings),
        )
        .err()
        .expect("TOTP binding must fail");
        assert_eq!(totp_err.code(), "invalid_params");

        // Valid pointers bind and RFC 6901 escaped tokens update in place.
        let bound = bind_json_body(
            Some(&body),
            &[
                JsonSecret {
                    pointer: "/items/0".to_owned(),
                    placeholder: "api_token".to_owned(),
                },
                JsonSecret {
                    pointer: "/nested/a~1b~0c".to_owned(),
                    placeholder: "api_token".to_owned(),
                },
            ],
            Some(&settings),
        )
        .expect("valid pointers must bind");

        let mut updated = bound.body;
        set_pointer(&mut updated, "/items/0", Value::String("first".to_owned()));
        set_pointer(
            &mut updated,
            "/nested/a~1b~0c",
            Value::String("escaped".to_owned()),
        );
        assert_eq!(updated["items"][0], json!("first"));
        assert_eq!(updated["nested"]["a/b~c"], json!("escaped"));
    }
}
