//! Preflight compatibility checks for fetch tiers, `fetch.strict_http`,
//! `fetch.light_browser`, `fetch.encoding`, `fetch.backend`, and
//! `crawl.content_types` (ADRs 0020, 0033, 0048, 0086, 0093, 0118, 0119).

use goodfetch_engine::run::StrictHttpConflict;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError, named};
use goodfetch_protocol::foxhound::crawl::CRAWL_CONTENT_TYPES;
use goodfetch_protocol::foxhound::fetch::{
    FETCH_BACKEND, FETCH_ENCODING, FETCH_HEDGE_ENABLED, FETCH_LIGHT_BROWSER, FETCH_TIER,
    FETCH_TIER_RACE, FetchTier,
};
use goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SETTING_INVALID, SettingInvalidDetails,
    SettingsLayer,
};

use super::FetchTiers;
use super::http_tier::proxied;
use super::provenance::{forced, refuse_redirect_max};
use crate::backend;
use crate::choice::LabelSettings;
use crate::content_types::ContentTypes;

impl FetchTiers {
    /// Refuses a Run whose `fetch.tier`, its own or one of its Labels' in
    /// `labels`, forces a tier this engine does not build yet, with
    /// `capability_unavailable` naming the setting, one that hedges or
    /// races its tiers where the second copy could never start, one
    /// whose `fetch.encoding` names no encoding, and one whose
    /// `crawl.content_types` is no list of media ranges.
    ///
    /// # Errors
    ///
    /// `capability_unavailable` for `discovered_api`, which replays a plan
    /// only a browser sample gives, for `light_browser` where
    /// `fetch.light_browser` does not allow it, and naming
    /// `fetch.light_browser` when it allows the tier beside a proxy, which
    /// Lightpanda's requests would leave past; `setting_invalid`
    /// for a Run's `fetch.encoding` that is no WHATWG Encoding label, its
    /// `crawl.content_types` that is no list of media ranges (ADR 0119)
    /// and a `fetch.redirect.max` outside 1 to 19 (ADR 0118);
    /// `setting_not_applicable` for hedges or `fetch.tier_race` switched on
    /// while a domain admits one request at a time (ADR 0086).
    pub fn check(
        settings: &Resolved,
        labels: &LabelSettings,
        context: &CallContext,
    ) -> Result<(), CallError> {
        refuse_strict_http_conflicts(settings, labels)?;
        let pool_sources = run_pool_sources(settings);
        goodfetch_page::run_signing_plan_for_sources(settings, &pool_sources, context)?;
        Self::check_tier_rules(settings, labels)
    }

    /// Runs every tier and `fetch.strict_http` compatibility check that does
    /// not require a [`CallContext`] (for reopen validation on `run.resume`
    /// and `run.retry_failed`, Spec #4754 / #4850).
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::check`], excluding signing-plan checks.
    pub fn check_without_context(
        settings: &Resolved,
        labels: &LabelSettings,
    ) -> Result<(), CallError> {
        refuse_strict_http_conflicts(settings, labels)?;
        Self::check_tier_rules(settings, labels)
    }

    fn check_tier_rules(settings: &Resolved, labels: &LabelSettings) -> Result<(), CallError> {
        goodfetch_frontier::refuse_second_copies(settings, &FETCH_HEDGE_ENABLED)?;
        goodfetch_frontier::refuse_second_copies(settings, &FETCH_TIER_RACE)?;
        refuse_redirect_max(settings)?;
        refuse_light_beside_a_proxy(settings)?;
        if let Some(effective) = settings.effective(&FETCH_ENCODING) {
            crate::choice::encoding("the Run", &effective.value)?;
        }
        if let Some(effective) = settings.effective(&FETCH_BACKEND)
            && let Some(name) = effective.value.as_str()
            && let Err(reason) = backend::validate_name(name)
        {
            return Err(CallError::new(
                &SETTING_INVALID,
                format!(
                    "`fetch.backend` is {:?} in {}, which {reason}.",
                    name,
                    effective.layer.as_str()
                ),
                &SettingInvalidDetails {
                    key: FETCH_BACKEND.name.to_owned(),
                    layer: Some(effective.layer),
                    reason: format!("{name:?} {reason}"),
                    limit: None,
                    fix: None,
                },
            ));
        }
        if let Some(effective) = settings.effective(&CRAWL_CONTENT_TYPES) {
            ContentTypes::of(&effective.value).map_err(|reason| {
                CallError::new(
                    &SETTING_INVALID,
                    format!(
                        "`crawl.content_types` is {} in {}, which {reason}.",
                        effective.value,
                        effective.layer.as_str()
                    ),
                    &SettingInvalidDetails {
                        key: CRAWL_CONTENT_TYPES.name.to_owned(),
                        layer: Some(effective.layer),
                        reason: format!("{} {reason}", effective.value),
                        limit: None,
                        fix: None,
                    },
                )
            })?;
        }
        let run = forced(settings).map(|(tier, layer)| (tier, layer, None));
        let by_label = labels
            .forced()
            .map(|(label, tier)| (tier, SettingsLayer::Run, Some(label)));
        let light = Self::light_allowed(settings);
        for (tier, layer, label) in run.into_iter().chain(by_label) {
            if tier == FetchTier::LightBrowser && !light {
                return Err(light_unavailable(settings, layer, label));
            }
        }
        Ok(())
    }

    /// Checks that every Fetch backend capability required by
    /// `fetch.backend_capabilities` is proved before the crawl Run starts
    /// (ADR 0033; spec #597, issue 1124).
    ///
    /// # Errors
    ///
    /// `capability_unavailable` when any required capability is unproved,
    /// failed, or missing.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Reads Plugin store metadata without mutating any state.
    pub async fn check_backend_capabilities(
        settings: &Resolved,
        home: &goodfetch_engine::home::Home,
        blocking: &goodfetch_engine::tasks::BlockingThreads,
    ) -> Result<(), CallError> {
        backend::check_required_capabilities(settings, home, blocking).await
    }
}

/// Rejects any resolved setting or Label policy that requires a browser before
/// choosing tiers, preparing executables or dispatching when
/// `fetch.strict_http` is enabled (Spec #4754 / #4850; ADR 0048).
fn refuse_strict_http_conflicts(
    settings: &Resolved,
    labels: &LabelSettings,
) -> Result<(), CallError> {
    if !settings.is_strict_http() {
        return Ok(());
    }
    goodfetch_engine::run::refuse_strict_http_run_conflicts(settings)?;
    refuse_strict_http_label_conflicts(labels)
}

fn refuse_strict_http_label_conflicts(labels: &LabelSettings) -> Result<(), CallError> {
    for (label, tier) in labels.forced() {
        if tier != FetchTier::Http {
            return Err(StrictHttpConflict::TIER.at(
                SettingsLayer::Run,
                format_args!(
                    "Label `{label}` forcing `fetch.tier: {}`: set `fetch.tier` to `http` or `auto`, or disable `fetch.strict_http`.",
                    tier.as_str()
                ),
            ));
        }
    }
    for (label, http_from) in labels.own_http_from() {
        if http_from == crate::choice::HttpFrom::Browser {
            return Err(StrictHttpConflict::HTTP_FROM.at(
                SettingsLayer::Run,
                format_args!(
                    "Label `{label}` setting `fetch.http_from: browser`: remove `fetch.http_from: browser` or disable `fetch.strict_http`."
                ),
            ));
        }
    }
    Ok(())
}

/// Refuses a Run that allows the light-browser tier beside a proxy: the
/// light-browser bridge connects to sites directly, so Lightpanda's
/// requests would show them the machine's own address the proxy hides,
/// until the bridge chains through the Session's proxy.
///
/// # Errors
///
/// `capability_unavailable` naming `fetch.light_browser`.
fn refuse_light_beside_a_proxy(settings: &Resolved) -> Result<(), CallError> {
    let Some(allowed) = settings
        .effective(&FETCH_LIGHT_BROWSER)
        .filter(|effective| effective.value == serde_json::Value::Bool(true))
    else {
        return Ok(());
    };
    let Some((key, proxied)) = proxied(settings) else {
        return Ok(());
    };
    Err(CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "`{light}` allows the `light_browser` tier in {}, whose requests Lightpanda sends past the Run's proxy, which `{proxy}` sets in {}: switch `{light}` off, or unset `{proxy}`.",
            allowed.layer.as_str(),
            proxied.layer.as_str(),
            light = named::setting_in(FETCH_LIGHT_BROWSER.name, allowed.layer),
            proxy = named::setting_in(key, proxied.layer),
        ),
        &CapabilityUnavailableDetails {
            key: FETCH_LIGHT_BROWSER.name.to_owned(),
            layer: allowed.layer,
            kind: FetchTier::LightBrowser.as_str().to_owned(),
            fix: "`fetch.light_browser: false`".to_owned(),
        },
    ))
}

/// `capability_unavailable` for `fetch.tier: light_browser` forced in
/// `layer`, or by `label`, where `settings` do not allow the tier: naming
/// `fetch.light_browser` while it is off, else this platform, for which
/// Lightpanda builds nothing (ADRs 0020 and 0093).
fn light_unavailable(settings: &Resolved, layer: SettingsLayer, label: Option<&str>) -> CallError {
    let set = label.map_or_else(
        || layer.as_str().to_owned(),
        |label| format!("the Label `{label}`"),
    );
    let switched_on: bool = settings.get(&FETCH_LIGHT_BROWSER);
    let (key, fix, message) = if switched_on {
        (
            FETCH_TIER.name,
            "`fetch.tier: auto`",
            format!(
                "Lightpanda builds nothing for this platform, so no crawl request is fetched on the `light_browser` tier, which `fetch.tier` forces in {set}: set `fetch.tier` to `auto`, `http` or `browser`."
            ),
        )
    } else {
        (
            FETCH_LIGHT_BROWSER.name,
            "`fetch.light_browser: true`",
            format!(
                "`fetch.tier` forces the `light_browser` tier in {set}, which the Run does not allow: switch `fetch.light_browser` on, or set `fetch.tier` to `auto`, `http` or `browser`."
            ),
        )
    };
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        message,
        &CapabilityUnavailableDetails {
            key: key.to_owned(),
            layer,
            kind: FetchTier::LightBrowser.as_str().to_owned(),
            fix: fix.to_owned(),
        },
    )
}

/// The Run's resolved `session.pool.sources` list, empty when unset or `null`.
pub(crate) fn run_pool_sources(settings: &Resolved) -> Vec<SessionSource> {
    let Some(effective) = settings.effective(&SESSION_POOL_SOURCES) else {
        return Vec::new();
    };
    serde_json::from_value::<Option<Vec<SessionSource>>>(effective.value.clone())
        .ok()
        .flatten()
        .unwrap_or_default()
}
