//! Shared Crawl configuration preflight validation consumed by `crawl.start`,
//! `crawl.run_handler`, and `crawl.run_hook` (Spec #5186, ticket #5194).
//!
//! Keeps analysis-budget, Label, Session-setting, servability, Dataset, feed
//! staging, Hook, Fetch-tier, and Frontier invariant validation in one owner
//! module so single-attempt testing operations never drift from live Crawl
//! startup rules.

use std::collections::BTreeMap;

use goodfetch_dataset::Datasets;
use goodfetch_engine::response_limits::check_analysis_budget;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{FetchTiers, LabelSettings};
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_session_pool::LabelPools;

use crate::invariants::Invariants;
use crate::servable::KeptResponsesPreflight;
use crate::{hooks, labels, servable};

/// Execution mode for shared Crawl configuration preflight.
pub(crate) enum PreflightMode<'a> {
    /// Full `crawl.start`: enforces every servability rule (including
    /// non-strict forced non-browser tiers carrying `fetch.kept_responses.urls`),
    /// checks login-pool HTTP transport rules, and validates all declared Hooks.
    CrawlStart {
        hooks: &'a [CrawlHookDeclaration],
        pages: Option<Datasets>,
    },
    /// Single-attempt `crawl.run_handler` or `crawl.run_hook` (ADRs 0105 and
    /// 0110): compiles `fetch.kept_responses.urls` patterns and enforces
    /// `fetch.strict_http` conflicts while deferring non-strict forced `http`
    /// or `browser_fetch` Labels carrying `fetch.kept_responses.urls` to
    /// in-attempt `browser_required`, and validates declared Hooks when
    /// `hooks` is `Some` (`crawl.run_hook`).
    SingleAttempt {
        hooks: Option<&'a [CrawlHookDeclaration]>,
    },
}

/// Validated Crawl configuration artifacts produced once by [`validate`].
pub(crate) struct ValidatedPreflight {
    pub(crate) label_settings: LabelSettings,
    pub(crate) label_pools: LabelPools,
    pub(crate) label_names: Vec<String>,
    pub(crate) label_resolved: Vec<Resolved>,
    pub(crate) avoid_trap_links: labels::TrapLinksAvoidance,
    pub(crate) labels: labels::Declared,
    pub(crate) datasets: Datasets,
    pub(crate) invariants: Invariants,
}

/// Runs the shared Crawl configuration preflight for `crawl.start`,
/// `crawl.run_handler`, and `crawl.run_hook`.
pub(crate) fn validate(
    settings: &RunSettings,
    labels_map: &BTreeMap<String, LabelDeclaration>,
    dataset_declarations: &[DatasetDeclaration],
    mode: PreflightMode<'_>,
    context: &CallContext,
) -> Result<ValidatedPreflight, CallError> {
    let resolved = settings.resolved();
    check_analysis_budget(resolved)?;

    let label_settings = LabelSettings::of(labels_map)?;
    let label_pools = LabelPools::of(labels_map)?;
    let (label_names, label_resolved) =
        labels::check_label_session_settings(settings, &label_settings, &label_pools, context)?;

    let (kept_mode, hooks_to_validate, pages, is_crawl_start) = match mode {
        PreflightMode::CrawlStart { hooks, pages } => {
            (KeptResponsesPreflight::Enforce, Some(hooks), pages, true)
        }
        PreflightMode::SingleAttempt { hooks } => (
            KeptResponsesPreflight::DeferForcedNonStrict,
            hooks,
            None,
            false,
        ),
    };

    servable::check_with(resolved, &label_settings, kept_mode)?;
    let fragments = labels::Fragments::of(resolved, &label_settings);
    let avoid_trap_links = labels::TrapLinksAvoidance::of(resolved, &label_settings);
    let labels = labels::Declared::of(labels_map, fragments.clone(), resolved)?;
    servable::check_strict_http_label_sources(resolved, &label_pools)?;
    if is_crawl_start {
        labels.sends_from_login_pools(resolved)?;
    }
    servable::check_light_browser_login_pools(resolved, &label_settings, &label_pools)?;

    let datasets = pages.map_or_else(|| Datasets::declare(dataset_declarations), Ok)?;
    labels.validate_feed_datasets(&datasets)?;

    if let Some(declared_hooks) = hooks_to_validate {
        hooks::validate(
            declared_hooks,
            labels_map,
            &datasets,
            &label_settings,
            resolved,
        )?;
    }

    let label_sources = servable::label_sources(&label_pools);
    FetchTiers::check_with_label_sources(resolved, &label_settings, &label_sources, context)?;
    let invariants =
        Invariants::of_settings(resolved, labels_map, fragments, avoid_trap_links.clone())?;

    Ok(ValidatedPreflight {
        label_settings,
        label_pools,
        label_names,
        label_resolved,
        avoid_trap_links,
        labels,
        datasets,
        invariants,
    })
}
