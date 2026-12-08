//! Saved identity stealth bindings and reuse rules (ADRs 0035 and 0089;
//! spec #599; ticket #1042):
//!
//! - Access mode and proxy binding consistency checks, refusing contradictions
//!   with `saved_identity_mismatch` (`ProgramError`, not retryable) whose
//!   details name what the identity was saved with and what was asked;
//! - Sticky-session token selection for hosted Proxy providers so a later run
//!   reuses the same sticky exit when the provider supports it, and otherwise
//!   matches country and proxy kind;
//! - Version-field refresh through `refresh_version_fields` when a Saved
//!   identity is reused after the browser moved to a new major;
//! - Provenance recording of Saved identity reuse (including `was_lent` so the
//!   next run knows `Runtime` was enabled on it, and never the seed).

use goodfetch_engine::CallError;
use goodfetch_identity_profile::{BrowserVersion, IdentityProfile, refresh_version_fields};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::identity::{SAVED_IDENTITY_MISMATCH, SavedIdentityMismatchDetails};
use goodfetch_protocol::session_export::SavedProxyBinding;
use serde_json::json;

use crate::access_mode::AccessMode;
use crate::browser_run::BrowserRun;
use crate::trace;

/// Provenance action recorded when a Session opens from a Saved identity.
pub(crate) const SAVED_IDENTITY_REUSED_ACTION: &str = "saved_identity_reused";

/// Refuses reusing a Saved identity under a different Access mode (ADR 0035).
pub(crate) fn check_access_mode(
    name: &str,
    saved_mode: &str,
    requested: AccessMode,
) -> Result<(), CallError> {
    let actual = requested.as_str();
    if saved_mode != actual {
        return Err(CallError::new(
            &SAVED_IDENTITY_MISMATCH,
            format!(
                "Saved identity `{name}` was saved under Access mode `{saved_mode}` and cannot be reused under `{actual}` (ADR 0035)."
            ),
            &SavedIdentityMismatchDetails {
                name: name.to_owned(),
                field: "access_mode".to_owned(),
                expected: saved_mode.to_owned(),
                actual: actual.to_owned(),
                fix: format!(
                    "Open the Session with `browser.access_mode: \"{saved_mode}\"` or open a fresh Session with `source: null`."
                ),
            },
        ));
    }
    Ok(())
}

/// Refuses reusing a Saved identity with an inconsistent proxy binding
/// (ADR 0035).
pub(crate) fn check_proxy_binding(
    name: &str,
    expected: Option<&SavedProxyBinding>,
    actual: Option<&SavedProxyBinding>,
) -> Result<(), CallError> {
    match (expected, actual) {
        (None, None) => Ok(()),
        (None, Some(actual)) => Err(CallError::new(
            &SAVED_IDENTITY_MISMATCH,
            format!(
                "Saved identity `{name}` was saved with direct egress and cannot be reused through a proxy (ADR 0035)."
            ),
            &SavedIdentityMismatchDetails {
                name: name.to_owned(),
                field: "proxy".to_owned(),
                expected: "direct".to_owned(),
                actual: describe_proxy(actual),
                fix: "Clear `proxy.server` / `proxy.provider` or open a fresh Session.".to_owned(),
            },
        )),
        (Some(expected), None) => Err(CallError::new(
            &SAVED_IDENTITY_MISMATCH,
            format!(
                "Saved identity `{name}` was saved through proxy `{}` and cannot be reused with direct egress (ADR 0035).",
                describe_proxy(expected)
            ),
            &SavedIdentityMismatchDetails {
                name: name.to_owned(),
                field: "proxy".to_owned(),
                expected: describe_proxy(expected),
                actual: "direct".to_owned(),
                fix: format!(
                    "Configure a proxy matching `{}` or open a fresh Session.",
                    describe_proxy(expected)
                ),
            },
        )),
        (Some(expected), Some(actual)) => {
            if proxy_bindings_consistent(expected, actual) {
                Ok(())
            } else {
                Err(CallError::new(
                    &SAVED_IDENTITY_MISMATCH,
                    format!(
                        "Saved identity `{name}` was saved with proxy `{}` which is inconsistent with `{}` (ADR 0035).",
                        describe_proxy(expected),
                        describe_proxy(actual)
                    ),
                    &SavedIdentityMismatchDetails {
                        name: name.to_owned(),
                        field: "proxy".to_owned(),
                        expected: describe_proxy(expected),
                        actual: describe_proxy(actual),
                        fix: format!(
                            "Use a proxy consistent with `{}` or open a fresh Session.",
                            describe_proxy(expected)
                        ),
                    },
                ))
            }
        }
    }
}

/// Non-secret human-readable summary of a [`SavedProxyBinding`] for error
/// details. Never includes sticky-session tokens or credentials.
pub(crate) fn describe_proxy(binding: &SavedProxyBinding) -> String {
    let mut parts = Vec::new();
    if let Some(provider) = &binding.provider {
        parts.push(format!("provider={provider}"));
    }
    if let Some(kind) = &binding.kind {
        parts.push(format!("kind={}", kind.as_str()));
    }
    if let Some(country) = &binding.country {
        parts.push(format!("country={country}"));
    }
    if let Some(server) = &binding.server {
        parts.push(format!("server={server}"));
    }
    if parts.is_empty() {
        "proxy".to_owned()
    } else {
        parts.join(", ")
    }
}

/// Whether `actual` is consistent with the Saved identity's `expected` proxy
/// binding (ADR 0035):
/// - Hosted/provider-backed bindings match on provider, country, and proxy kind
///   (and reuse the saved sticky session when the provider supports it);
/// - Imported country/kind bindings without a provider match any proxy with
///   that country and kind (and server when also specified);
/// - Direct `proxy.server` bindings match exact `scheme://host:port`.
pub(crate) fn proxy_bindings_consistent(
    expected: &SavedProxyBinding,
    actual: &SavedProxyBinding,
) -> bool {
    if expected.provider.is_some() || expected.country.is_some() || expected.kind.is_some() {
        if let Some(exp_p) = &expected.provider {
            if actual.provider.as_deref() != Some(exp_p.as_str()) {
                return false;
            }
            if expected.country != actual.country {
                return false;
            }
        } else if let Some(exp_c) = &expected.country
            && actual.country.as_deref() != Some(exp_c.as_str())
        {
            return false;
        }
        if let Some(exp_k) = expected.kind
            && actual.kind != Some(exp_k)
        {
            return false;
        }
        if let Some(exp_s) = &expected.server
            && expected.provider.is_none()
            && actual.server.as_deref() != Some(exp_s.as_str())
        {
            return false;
        }
        return true;
    }
    expected.server.is_some() && expected.server == actual.server
}

/// Returns the saved sticky-session token to reuse when the opening Session's
/// `configured_provider` matches the Saved identity's proxy provider
/// (ADR 0035; ticket #1042).
pub(crate) fn sticky_session_for<'a>(
    saved: Option<&'a SavedProxyBinding>,
    configured_provider: Option<&str>,
) -> Option<&'a str> {
    let binding = saved?;
    let provider = configured_provider?;
    if binding.provider.as_deref() != Some(provider) {
        return None;
    }
    binding.sticky_session.as_deref()
}

/// Refreshes `profile`'s version fields (user agent, client hints, HTTP
/// profile headers, and `navigator.app_version`) to match the running browser
/// reporting `product` (such as `Chrome/156.0.8078.4` or
/// `HeadlessChrome/156.0.8078.4`), keeping every other Identity profile value
/// fixed (ADR 0035; ticket #1042).
pub(crate) fn refresh_profile_for_browser(profile: &mut IdentityProfile, product: Option<&str>) {
    if let Some(version) = product
        .and_then(|product| product.split_once('/'))
        .and_then(|(_, version)| BrowserVersion::parse(version))
    {
        refresh_version_fields(profile, version);
    }
}

/// Records in Run trace Provenance that `session` reused Saved identity `name`
/// (including `was_lent` so the next run knows whether `Runtime` was enabled
/// during a prior Lent-page attach, ADR 0089; never the seed).
pub(crate) async fn record_reuse_provenance(
    run: &BrowserRun,
    session: &SessionId,
    name: &str,
    access_mode: &str,
    was_lent: bool,
) {
    trace::provenance(
        &run.trace,
        json!({
            "action": SAVED_IDENTITY_REUSED_ACTION,
            "session_id": session,
            "name": name,
            "access_mode": access_mode,
            "was_lent": was_lent,
        }),
    )
    .await;
}

#[cfg(test)]
mod tests;
