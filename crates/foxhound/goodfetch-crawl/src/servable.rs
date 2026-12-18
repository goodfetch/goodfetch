//! The refusal at a crawl's start of a setting that can never serve (ADRs
//! 0110 and 0120; spec #582): a scope, the Run or one of its Labels, that
//! keeps responses for its handler (`fetch.kept_responses.urls`) while its
//! requests are forced onto `http` or `browser_fetch`, whose pages run no
//! script, or that keeps its URLs' fragments (`crawl.keep_url_fragment`)
//! while they are forced onto a document tier, where every fragment would
//! fetch the same document again, fails the start with
//! `setting_not_applicable`, before the Run begins and ahead of the tier's
//! own refusal.

use std::collections::BTreeMap;

use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{FetchTiers, KeptResponsesConfig, LabelSettings, RunTier, SetTier};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::foxhound::fetch::{
    FETCH_KEPT_RESPONSES_URLS, FETCH_STRICT_HTTP, FETCH_TIER, FetchTier, KeptResponseUrl,
};
use goodfetch_protocol::foxhound::frontier::CRAWL_KEEP_URL_FRAGMENT;
use goodfetch_protocol::settings::{
    SETTING_NOT_APPLICABLE, SettingNotApplicableDetails, SettingsLayer,
};
use serde_json::Value;

/// What one scope's requests are given: the tier forced on them, if any,
/// and whether they keep fragments and responses.
struct Served<'a> {
    /// The Label, or `None` for the Run's own requests.
    label: Option<&'a str>,
    /// The layer that set what is refused.
    layer: SettingsLayer,
    tier: RunTier,
    keeps_fragment: bool,
    keeps_responses: bool,
}

/// Refuses the crawl whose Run resolved `settings` and whose Labels set
/// `labels` when a scope's settings can never be served.
///
/// # Errors
///
/// `setting_not_applicable` naming `fetch.kept_responses.urls` or
/// `crawl.keep_url_fragment`, or `pattern_unsupported` when a Run-level
/// `fetch.kept_responses.urls` entry does not compile.
pub(crate) fn check(settings: &Resolved, labels: &LabelSettings) -> Result<(), CallError> {
    let run_tier = FetchTiers::run_tier(settings);
    let set = |setting: &Setting, keeps: fn(&Value) -> bool| {
        settings
            .effective(setting)
            .filter(|effective| keeps(&effective.value))
            .map(|effective| effective.layer)
    };
    let run_fragment = set(&CRAWL_KEEP_URL_FRAGMENT, |value| {
        *value == Value::Bool(true)
    });
    let run_responses = set(&FETCH_KEPT_RESPONSES_URLS, |value| {
        value
            .as_array()
            .is_some_and(|patterns| !patterns.is_empty())
    });
    let run = Served {
        label: None,
        layer: run_fragment.or(run_responses).unwrap_or(SettingsLayer::Run),
        tier: run_tier.clone(),
        keeps_fragment: run_fragment.is_some(),
        keeps_responses: run_responses.is_some(),
    };
    let (run_keeps_fragment, run_keeps_responses) = (run.keeps_fragment, run.keeps_responses);
    let by_label = labels.tiers().map(move |(label, tier)| Served {
        label: Some(label),
        layer: SettingsLayer::Run,
        tier: match (&run_tier, tier) {
            (RunTier::StrictHttp, _) => RunTier::StrictHttp,
            (_, SetTier::Unset) => run_tier.clone(),
            (_, SetTier::Auto) => RunTier::Auto,
            (_, SetTier::Forced(tier)) => RunTier::Forced(tier),
        },
        keeps_fragment: labels.keeps_fragment(label).unwrap_or(run_keeps_fragment),
        keeps_responses: labels.keeps_responses(label).unwrap_or(run_keeps_responses),
    });
    let scopes: Vec<Served<'_>> = std::iter::once(run).chain(by_label).collect();
    for scope in &scopes {
        let (tier, strict_http) = match &scope.tier {
            RunTier::Forced(tier) => (tier, false),
            RunTier::StrictHttp => (&FetchTier::Http, true),
            RunTier::Auto => continue,
        };
        if scope.keeps_responses && matches!(tier, FetchTier::Http | FetchTier::BrowserFetch) {
            return Err(never_served(
                scope,
                tier,
                strict_http,
                FETCH_KEPT_RESPONSES_URLS.name,
                "keeps responses for its handler, which only a tier that runs the page's scripts, or `discovered_api`, can keep",
            ));
        }
        if scope.keeps_fragment
            && matches!(
                tier,
                FetchTier::Http | FetchTier::BrowserFetch | FetchTier::DiscoveredApi
            )
        {
            return Err(never_served(
                scope,
                tier,
                strict_http,
                CRAWL_KEEP_URL_FRAGMENT.name,
                "keeps its URLs' fragments, whose views only a tier that runs the page's scripts serves: on a document tier every fragment would fetch the same document again",
            ));
        }
    }
    if let Some(effective) = settings.effective(&FETCH_KEPT_RESPONSES_URLS)
        && let Some(items) = effective.value.as_array()
        && !items.is_empty()
    {
        let patterns: Vec<KeptResponseUrl> = items
            .iter()
            .filter_map(|item| serde_json::from_value(item.clone()).ok())
            .collect();
        let _ = KeptResponsesConfig::compile(&patterns, 0)?;
    }
    Ok(())
}

/// `setting_not_applicable` for `key`, which `scope` sets and which `why`,
/// on the `tier` forced on its requests.
fn never_served(
    scope: &Served<'_>,
    tier: &FetchTier,
    strict_http: bool,
    key: &str,
    why: &str,
) -> CallError {
    let tier = tier.as_str();
    let (message, fix) = if strict_http {
        (
            format!(
                "{} sets `{key}`, but `{}` prohibits browser work and forces the `{tier}` tier, so it could never be served: it {why}. Disable `{}` or leave `{key}` unset.",
                capitalized(&named(scope)),
                FETCH_STRICT_HTTP.name,
                FETCH_STRICT_HTTP.name,
            ),
            format!("`{}: false`", FETCH_STRICT_HTTP.name),
        )
    } else {
        (
            format!(
                "{} sets `{key}`, but its requests are forced onto the `{tier}` tier with `{}`, so it could never be served: it {why}. Set `{}` to `auto` or `browser` for it, or leave `{key}` unset.",
                capitalized(&named(scope)),
                FETCH_TIER.name,
                FETCH_TIER.name,
            ),
            format!(
                "`{}: auto` or `{}: browser`",
                FETCH_TIER.name, FETCH_TIER.name
            ),
        )
    };
    CallError::new(
        &SETTING_NOT_APPLICABLE,
        message,
        &SettingNotApplicableDetails {
            key: key.to_owned(),
            layer: scope.layer,
            fix,
        },
    )
}

/// How a message names `scope`.
fn named(scope: &Served<'_>) -> String {
    scope.label.map_or_else(
        || "the Run".to_owned(),
        |label| format!("the Label `{label}`"),
    )
}

/// `text` with its first letter capitalized.
fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

/// Validates `fetch.strict_http`, tier rules, servability, and Label browser
/// session sources for a resumed or retried crawl before opening delivery
/// (Spec #4754 / #4850).
pub(crate) fn check_reopen_settings(
    settings: &Resolved,
    declared: &BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    context: Option<&CallContext>,
) -> Result<(), CallError> {
    let stripped = crate::feed_staging::strip_feed_settings(declared);
    let label_settings = LabelSettings::of(stripped.as_ref())?;
    let label_pools = goodfetch_session_pool::LabelPools::of(declared)?;
    check(settings, &label_settings)?;
    check_strict_http_label_sources(settings, &label_pools)?;
    match context {
        Some(context) => FetchTiers::check(settings, &label_settings, context),
        None => FetchTiers::check_without_context(settings, &label_settings),
    }
}

/// Refuses Label-scoped browser-backed `session.source` or
/// `session.pool.sources` when `fetch.strict_http` is enabled (Spec #4754 / #4850).
pub(crate) fn check_strict_http_label_sources(
    settings: &Resolved,
    label_pools: &goodfetch_session_pool::LabelPools,
) -> Result<(), CallError> {
    if !FetchTiers::strict_http(settings) {
        return Ok(());
    }
    for entry in label_pools.own_source_entries() {
        if entry
            .source
            .is_some_and(goodfetch_fetch_tier::source_requires_browser)
        {
            return Err(CallError::new(
                &SETTING_NOT_APPLICABLE,
                format!(
                    "`fetch.strict_http` prohibits browser work, which conflicts with Label `{}` setting a browser-backed `session.source`: remove the browser source or disable `fetch.strict_http`.",
                    entry.label
                ),
                &SettingNotApplicableDetails {
                    key: goodfetch_protocol::settings::SESSION_SOURCE.name.to_owned(),
                    layer: SettingsLayer::Run,
                    fix: "`fetch.strict_http: false` or remove the browser `session.source`"
                        .to_owned(),
                },
            ));
        }
        if entry
            .sources
            .iter()
            .any(goodfetch_fetch_tier::source_requires_browser)
        {
            return Err(CallError::new(
                &SETTING_NOT_APPLICABLE,
                format!(
                    "`fetch.strict_http` prohibits browser work, which conflicts with Label `{}` setting a browser-backed entry in `session.pool.sources`: remove browser sources or disable `fetch.strict_http`.",
                    entry.label
                ),
                &SettingNotApplicableDetails {
                    key: goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES
                        .name
                        .to_owned(),
                    layer: SettingsLayer::Run,
                    fix: "`fetch.strict_http: false` or remove the browser `session.pool.sources` entry".to_owned(),
                },
            ));
        }
    }
    Ok(())
}
