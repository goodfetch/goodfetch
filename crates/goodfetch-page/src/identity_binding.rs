//! Canonical Saved identity binding rules (ADRs 0035, 0056 and 0089; ticket
//! #1042): deterministic Identity profile regeneration from a saved seed and
//! narrowing, Access mode and proxy binding consistency checks, hosted
//! sticky-session reuse selection, and reuse Provenance +
//! `stealth_runtime_allowed` warning emission.

#[cfg(test)]
mod tests;

use goodfetch_engine::CallError;
use goodfetch_engine::saved_identities::SavedIdentityNarrowing;
use goodfetch_identity_profile::{
    Constraints, EngineFamily, ExitFacts, IdentityProfile, IdentitySeed, NarrowingError, generate,
};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::identity::{SAVED_IDENTITY_MISMATCH, SavedIdentityMismatchDetails};
use goodfetch_protocol::run::RunWarning;
use goodfetch_protocol::run::warning::STEALTH_RUNTIME_ALLOWED;
use goodfetch_protocol::session_export::SavedProxyBinding;
use serde_json::json;

use crate::access_mode::{AccessMode, HOST_OS, SessionIdentityPlan};
use crate::browser_run::BrowserRun;
pub(crate) use crate::proxy_provider::is_valid_sticky_session;
use crate::trace;

/// The Provenance action recorded when a Session reuses a Saved identity.
const SAVED_IDENTITY_REUSED: &str = "saved_identity_reused";

/// Computes the effective narrowing to keep on a `stealth` Session that
/// generates an Identity profile: preserves `saved` when reusing a Saved
/// identity that recorded its narrowing, else records the current narrowing
/// pinned to [`HOST_OS`] (as non-`engine` Fingerprint methods keep the host
/// OS, #599 Q5). Returns `None` for non-`stealth` Sessions or when
/// `stealth.generated_identity` is off.
pub(crate) fn effective_narrowing(
    plan: &SessionIdentityPlan,
    saved: Option<&SavedIdentityNarrowing>,
) -> Option<SavedIdentityNarrowing> {
    let profile = plan.profile.as_ref()?;
    if !profile.generated_identity {
        return None;
    }
    if let Some(saved) = saved {
        return Some(saved.clone());
    }
    Some(SavedIdentityNarrowing {
        os: vec![HOST_OS.to_owned()],
        device: profile.device.clone(),
        brand: profile.brand.clone(),
    })
}

/// Regenerates a `stealth` Session's [`IdentityProfile`] from its saved
/// `seed`, `family`, and `saved` narrowing (pinned to [`HOST_OS`] while
/// non-`engine` Fingerprint methods keep the host OS, #599 Q5) so reusing a
/// Saved identity reproduces the exact Identity profile it was saved with
/// (ADR 0035, story 8-52).
///
/// # Errors
///
/// [`NarrowingError`] if the saved narrowing draws no browser from the
/// population on this host.
pub(crate) fn regenerate_from_saved(
    seed: IdentitySeed,
    family: EngineFamily,
    saved: &SavedIdentityNarrowing,
) -> Result<IdentityProfile, NarrowingError> {
    Constraints::narrowed(family, &saved.os, &saved.device, &saved.brand)?;
    let host = [HOST_OS.to_owned()];
    let constraints = Constraints::narrowed(family, &host, &saved.device, &saved.brand)?;
    Ok(generate(seed, &constraints, ExitFacts::default()))
}

/// Refuses reusing Saved identity `name` under an Access mode different from
/// `saved_mode` with `saved_identity_mismatch` (ADR 0035, story 8-54).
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

/// Refuses reusing Saved identity `name` with a proxy binding inconsistent
/// with `saved` (ADR 0035, story 8-54).
pub(crate) fn check_proxy_binding(
    name: &str,
    saved: Option<&SavedProxyBinding>,
    actual: Option<&SavedProxyBinding>,
) -> Result<(), CallError> {
    match (saved, actual) {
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

/// Returns the Saved identity's sticky session token only when both `saved`
/// and the opening Session name the same Proxy provider and the token
/// satisfies the hosted provider syntax (ADR 0035, story 8-52).
pub(crate) fn sticky_session_for_reuse<'a>(
    saved: Option<&'a SavedProxyBinding>,
    requested_provider: Option<&str>,
) -> Option<&'a str> {
    let provider = requested_provider?;
    let saved = saved?;
    (saved.provider.as_deref() == Some(provider))
        .then_some(saved.sticky_session.as_deref())
        .flatten()
        .filter(|token| is_valid_sticky_session(token))
}

/// Records Provenance for a Session reusing a Saved identity (never naming
/// `identity_seed`) and, when reusing a previously lent identity in `stealth`
/// without `stealth.allow_runtime`, emits `stealth_runtime_allowed` (ADRs 0035
/// and 0089; story 8-57).
pub(crate) async fn record_reuse(
    run: &BrowserRun,
    session: &SessionId,
    saved_name: &str,
    was_lent: bool,
    mode: AccessMode,
    runtime_already_allowed: bool,
) {
    trace::provenance(
        &run.trace,
        json!({
            "action": SAVED_IDENTITY_REUSED,
            "session_id": session,
            "name": saved_name,
            "access_mode": mode.as_str(),
            "was_lent": was_lent,
            "runtime_was_enabled": was_lent,
        }),
    )
    .await;
    if mode == AccessMode::Stealth && was_lent && !runtime_already_allowed {
        let warning = RunWarning {
            code: STEALTH_RUNTIME_ALLOWED.to_owned(),
            message: format!(
                "The `stealth` Session reused Saved identity `{saved_name}`, which was saved after a library attached to it via `page.lend()`: the browser's `Runtime` domain was previously enabled on this identity."
            ),
            sessions: vec![session.0.clone()],
            folder: None,
            path: None,
            details: None,
        };
        if let Err(error) = run.warnings.warn(warning).await {
            tracing::warn!(
                %error,
                "the `stealth_runtime_allowed` warning for a previously lent Saved identity was not kept"
            );
        }
    }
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
    if binding.sticky_session.is_some() {
        parts.push("sticky".to_owned());
    }
    if parts.is_empty() {
        "proxy".to_owned()
    } else {
        parts.join(", ")
    }
}

fn opt_eq_ascii_ignore_case(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => false,
    }
}

fn proxy_bindings_consistent(expected: &SavedProxyBinding, actual: &SavedProxyBinding) -> bool {
    if expected.provider.is_none() && expected.server.is_none() {
        if expected.sticky_session.is_some()
            || (expected.kind.is_none() && expected.country.is_none())
            || actual.provider.is_none()
        {
            return false;
        }
        if let Some(kind) = expected.kind
            && actual.kind != Some(kind)
        {
            return false;
        }
        if let Some(country) = expected.country.as_deref()
            && !actual
                .country
                .as_deref()
                .is_some_and(|actual_country| actual_country.eq_ignore_ascii_case(country))
        {
            return false;
        }
        return true;
    }
    if expected.provider.is_some() || actual.provider.is_some() {
        if expected.provider != actual.provider {
            return false;
        }
        if expected.kind != actual.kind {
            return false;
        }
        if !opt_eq_ascii_ignore_case(expected.country.as_deref(), actual.country.as_deref()) {
            return false;
        }
        if let Some(expected_sticky) = expected.sticky_session.as_deref() {
            return is_valid_sticky_session(expected_sticky)
                && actual.sticky_session.as_deref() == Some(expected_sticky);
        }
        return true;
    }
    if expected.server.is_none() || expected.server != actual.server {
        return false;
    }
    if expected.kind.is_some() && actual.kind.is_some() && expected.kind != actual.kind {
        return false;
    }
    if expected.country.is_some()
        && actual.country.is_some()
        && !opt_eq_ascii_ignore_case(expected.country.as_deref(), actual.country.as_deref())
    {
        return false;
    }
    true
}
