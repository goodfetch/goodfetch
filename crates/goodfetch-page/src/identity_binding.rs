//! Saved identity stealth bindings, reuse consistency checks, major-version
//! field refresh, and Lent-page Provenance tracking (spec #599; ADRs 0035,
//! 0089; ticket #1042).
//!
//! `identity_binding` adds area 8's binding semantics on top of area 5's
//! encrypted Saved identity store (`goodfetch_engine::saved_identities`):
//! - verifies Access mode and proxy binding consistency on reuse, refusing
//!   contradicting reuse with `saved_identity_mismatch` (`ProgramError`, not
//!   retryable) naming what was saved and what was asked;
//! - refreshes only browser version fields (`user_agent`, `client_hints`,
//!   `navigator.app_version`, and HTTP version headers) via
//!   [`refresh_version_fields`] when a Saved identity is reused on a newer
//!   browser major;
//! - records whether a reused Saved identity had a Lent-page attach (`Runtime`
//!   enabled, ADR 0089) in the Run trace's Provenance log without ever writing
//!   its Identity profile seed.

#[cfg(test)]
mod tests;

use goodfetch_engine::CallError;
use goodfetch_identity_profile::{BrowserVersion, IdentityProfile, refresh_version_fields};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::identity::{SAVED_IDENTITY_MISMATCH, SavedIdentityMismatchDetails};
use goodfetch_protocol::session_export::SavedProxyBinding;
use serde_json::{Value, json};

use crate::access_mode::AccessMode;

/// Provenance action recorded when a Session opens from a Saved identity.
pub(crate) const SAVED_IDENTITY_REUSED_ACTION: &str = "saved_identity_reused";

/// Refuses reusing a Saved identity under a different Access mode (ADR 0035).
///
/// # Errors
///
/// `saved_identity_mismatch` (`ProgramError`, not retryable) naming the saved
/// Access mode and the requested Access mode.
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
///
/// # Errors
///
/// `saved_identity_mismatch` (`ProgramError`, not retryable) naming what the
/// Saved identity was saved with and what the opening Session asked for.
pub(crate) fn check_proxy_binding(
    name: &str,
    saved_proxy: Option<&SavedProxyBinding>,
    actual: Option<&SavedProxyBinding>,
) -> Result<(), CallError> {
    match (saved_proxy, actual) {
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

/// Returns `identity` with its browser version fields refreshed to the build
/// reported by `product` (such as `HeadlessChrome/132.0.6834.11` or
/// `132.0.6834.11`), keeping every non-version value unchanged (ADR 0035).
pub(crate) fn refresh_for_product(
    identity: &IdentityProfile,
    product: Option<&str>,
) -> IdentityProfile {
    let mut refreshed = identity.clone();
    if let Some(version) = product.and_then(parse_product_version) {
        refresh_version_fields(&mut refreshed, version);
    }
    refreshed
}

/// Builds the Provenance mark recorded when a Session opens from a Saved
/// identity, carrying `was_lent` so a later run knows `Runtime` was enabled on
/// it (ADR 0089), and never carrying the Identity profile seed (ADR 0035).
pub(crate) fn provenance_reused(
    session: &SessionId,
    name: &str,
    access_mode: &str,
    was_lent: bool,
) -> Value {
    json!({
        "action": SAVED_IDENTITY_REUSED_ACTION,
        "session_id": session,
        "name": name,
        "access_mode": access_mode,
        "was_lent": was_lent,
        "runtime_previously_enabled": was_lent,
    })
}

fn parse_product_version(product: &str) -> Option<BrowserVersion> {
    let candidate = product
        .split_once('/')
        .map_or(product, |(_, version)| version);
    BrowserVersion::parse(candidate)
}

fn describe_proxy(binding: &SavedProxyBinding) -> String {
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

fn same_country(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

fn proxy_bindings_consistent(expected: &SavedProxyBinding, actual: &SavedProxyBinding) -> bool {
    // Provider-backed Saved identity: must keep the same provider, kind, and
    // country (and sticky session token when both carry one; ADR 0035).
    if let Some(exp_provider) = &expected.provider {
        if actual.provider.as_deref() != Some(exp_provider.as_str()) {
            return false;
        }
        if let Some(exp_kind) = expected.kind
            && actual.kind != Some(exp_kind)
        {
            return false;
        }
        if !same_country(expected.country.as_deref(), actual.country.as_deref()) {
            return false;
        }
        if let (Some(exp_sticky), Some(act_sticky)) =
            (&expected.sticky_session, &actual.sticky_session)
            && exp_sticky != act_sticky
        {
            return false;
        }
        return true;
    }

    // Imported Saved identity with country/kind constraints (no provider pinned):
    // any proxy matching those country, kind, and optional server constraints
    // is consistent.
    if expected.country.is_some() || expected.kind.is_some() {
        if let Some(exp_c) = &expected.country
            && !same_country(Some(exp_c.as_str()), actual.country.as_deref())
        {
            return false;
        }
        if let Some(exp_k) = expected.kind
            && actual.kind != Some(exp_k)
        {
            return false;
        }
        if let Some(exp_s) = &expected.server
            && actual.server.as_deref() != Some(exp_s.as_str())
        {
            return false;
        }
        return true;
    }

    // Direct `proxy.server` binding: must reuse the exact server without
    // switching to a provider.
    actual.provider.is_none() && expected.server.is_some() && expected.server == actual.server
}
