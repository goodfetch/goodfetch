//! Every module's entries, in one list: what the emitter writes into the
//! catalog, and what each Product's catalog holds, by the Product mark of
//! where each entry is defined (ADRs 0095 and 0099).

use serde_json::{Map, Value, json};

use crate::catalog::{
    Entries, ErrorCodeDefinition, KindPart, LabelValues, MetricLabel, Operation, Product, Setting,
    SharedType, Yielding,
};
use crate::{
    accounts, audit, block, browser_cache, checkpoint, connection, convert, daemon, dns, download,
    effect, egress, engine, events, executables, foxhound, governor, group, hook, hostile_input,
    http_listener, key_value_store, live_view, log, mcp, model, needs_you, notifications, ops,
    page, plugin, politeness, recipe, response_cache, response_limits, run, run_trace, sample,
    schedule, schema_validator, secrets, security, settings, site_preferences, skills, storage,
    tls, usage, versions,
};

/// Every module that defines entries.
pub const MODULES: [&Entries; 100] = [
    &connection::ENTRIES,
    &convert::ENTRIES,
    &log::ENTRIES,
    &mcp::ENTRIES,
    &daemon::ENTRIES,
    &http_listener::ENTRIES,
    &accounts::ENTRIES,
    &ops::ENTRIES,
    &governor::ENTRIES,
    &storage::ENTRIES,
    &browser_cache::ENTRIES,
    &dns::ENTRIES,
    &egress::ENTRIES,
    &response_limits::ENTRIES,
    &response_cache::ENTRIES,
    &hostile_input::ENTRIES,
    &tls::ENTRIES,
    &engine::ENTRIES,
    &events::ENTRIES,
    &needs_you::ENTRIES,
    &notifications::ENTRIES,
    &page::ENTRIES,
    &page::proxy::ENTRIES,
    &page::access_mode::ENTRIES,
    &page::emulation::ENTRIES,
    &page::identity::ENTRIES,
    &page::signing_key::ENTRIES,
    &page::cdp_url::ENTRIES,
    &live_view::ENTRIES,
    &executables::ENTRIES,
    &run::ENTRIES,
    &run::completeness::ENTRIES,
    &checkpoint::ENTRIES,
    &run_trace::ENTRIES,
    &key_value_store::ENTRIES,
    &schema_validator::ENTRIES,
    &effect::ENTRIES,
    &download::ENTRIES,
    &audit::ENTRIES,
    &secrets::ENTRIES,
    &security::ENTRIES,
    &sample::ENTRIES,
    &schedule::ENTRIES,
    &settings::ENTRIES,
    &settings::edit::ENTRIES,
    &usage::ENTRIES,
    &model::ENTRIES,
    &versions::ENTRIES,
    &skills::ENTRIES,
    &politeness::ENTRIES,
    &site_preferences::ENTRIES,
    &block::ENTRIES,
    &hook::ENTRIES,
    &plugin::ENTRIES,
    &plugin::add::ENTRIES,
    &plugin::approvals::ENTRIES,
    &plugin::extractor::ENTRIES,
    &group::ENTRIES,
    &plugin::hook::ENTRIES,
    &plugin::index::ENTRIES,
    &plugin::kinds::ENTRIES,
    &plugin::manage::ENTRIES,
    &plugin::net::ENTRIES,
    &plugin::notification::ENTRIES,
    &plugin::secret::ENTRIES,
    &plugin::setup::ENTRIES,
    &plugin::spend::ENTRIES,
    &plugin::update::ENTRIES,
    &recipe::ENTRIES,
    &foxhound::ENTRIES,
    &foxhound::continuous::ENTRIES,
    &foxhound::crawl::ENTRIES,
    &foxhound::read::ENTRIES,
    &foxhound::map::ENTRIES,
    &foxhound::batch::ENTRIES,
    &foxhound::fetch::ENTRIES,
    &foxhound::frontier::ENTRIES,
    &foxhound::hook::ENTRIES,
    &foxhound::dataset::ENTRIES,
    &foxhound::dataset_view::ENTRIES,
    &foxhound::export::ENTRIES,
    &foxhound::static_export::ENTRIES,
    &foxhound::outcomes::ENTRIES,
    &foxhound::rejections::ENTRIES,
    &foxhound::report::ENTRIES,
    &foxhound::run_handler::ENTRIES,
    &foxhound::run_hook::ENTRIES,
    &foxhound::session_pool::ENTRIES,
    &foxhound::settings::ENTRIES,
    &foxhound::sink::ENTRIES,
    &foxhound::sql_tab::ENTRIES,
    &foxhound::search::ENTRIES,
    &foxhound::erase::ENTRIES,
    &foxhound::block::ENTRIES,
    &foxhound::usage::ENTRIES,
    &foxhound::notifications::ENTRIES,
    &foxhound::warc::ENTRIES,
    &foxhound::mcp::ENTRIES,
    &foxhound::yield_check::ENTRIES,
    &foxhound::quality_compare::ENTRIES,
];

/// Every part a kind of Run adds to an entry's value (ADR 0102), which the
/// catalog's `kind_parts` lists so that its Product's SDKs type it.
pub const KIND_PARTS: [&KindPart; 1] = [&foxhound::progress::CRAWL_RUN_PROGRESS];

/// Every setting value that yields to another setting, which
/// `config explain` names in its `yields_to` (#2418).
pub const YIELDING: [&Yielding; 73] = [
    &foxhound::continuous::SINK_REPROBE_INTERVAL_YIELDS_TO_BATCH,
    &foxhound::continuous::SINK_FILES_ROTATE_SIZE_YIELDS_TO_BATCH,
    &foxhound::continuous::SINK_FILES_ROTATE_AFTER_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_CONTINUOUS_PRESET_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SYNDICATION_WEBSUB_MODE_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_POLICY_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_CHANGE_CHECK_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_ON_UNCHANGED_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_ON_ERROR_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_GONE_AFTER_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_CACHE_CONTROL_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_EXPIRES_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_RETRY_AFTER_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_CHANGEFREQ_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_PRIORITY_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_LASTMOD_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_TTL_YIELDS_TO_BATCH,
    &foxhound::continuous::REVISIT_SITE_HINTS_SY_UPDATE_PERIOD_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SITEMAP_NEWS_REVISIT_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SITEMAP_REVISIT_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_SYNDICATION_REVISIT_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_CONTINUOUS_MAX_ENTRY_AGE_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_CONTINUOUS_RETENTION_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_CONTINUOUS_MERGED_KEPT_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_CONTINUOUS_FORGET_AFTER_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_REVISIT_ORDER_YIELDS_TO_BATCH,
    &foxhound::continuous::CRAWL_REVISIT_DOMAIN_SHARE_YIELDS_TO_BATCH,
    &foxhound::continuous::KEEP_ALIVE_YIELDS_TO_CONTINUOUS,
    &foxhound::fetch::HTTP_FROM_YIELDS_TO_A_LOGIN,
    &foxhound::fetch::HTTP_FROM_YIELDS_TO_POOL_SOURCES,
    &page::access_mode::ACCESS_MODE_YIELDS_TO_BORROWED,
    &page::access_mode::HEADLESS_YIELDS_TO_BORROWED,
    &page::access_mode::HEADLESS_SHELL_YIELDS_TO_BORROWED,
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[0],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[1],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[2],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[3],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[4],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[5],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[6],
    &page::access_mode::ITEMS_YIELD_TO_BORROWED[7],
    &page::access_mode::SIGNING_YIELDS_TO_BORROWED[0],
    &page::access_mode::SIGNING_YIELDS_TO_BORROWED[1],
    &page::access_mode::SIGNING_YIELDS_TO_BORROWED[2],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[0],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[1],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[2],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[3],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[4],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[5],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[6],
    &page::access_mode::ITEMS_YIELD_TO_THE_ACCESS_MODE[7],
    &page::access_mode::SIGNING_YIELDS_TO_THE_ACCESS_MODE[0],
    &page::access_mode::SIGNING_YIELDS_TO_THE_ACCESS_MODE[1],
    &page::access_mode::SIGNING_YIELDS_TO_THE_ACCESS_MODE[2],
    &foxhound::fetch::CONTACT_YIELDS_TO_THE_ACCESS_MODE,
    &page::emulation::LOCALE_YIELDS_TO_AN_IMPORT,
    &page::emulation::TIMEZONE_YIELDS_TO_AN_IMPORT,
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[0],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[1],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[2],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[3],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[4],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[5],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[6],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[7],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[8],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[9],
    &page::emulation::EMULATION_YIELDS_TO_BORROWED[10],
];

/// A setting whose value unfolds into a named overlay of default values on
/// other settings (ADR 0028, ADR 0139, ADR 0142).
#[derive(Clone, Copy)]
pub struct PresetSource {
    /// The setting that selects the preset.
    pub setting: &'static Setting,
    /// Returns the preset values for a given value of `setting`.
    pub values: fn(&str) -> &'static [run::durability::PresetValue],
}

use crate::run::RUN_STATE_DURABILITY;

/// Every preset-selecting setting across Products, resolved before the keys
/// its presets unfold into (ADR 0139, ADR 0142).
pub const PRESET_SOURCES: [PresetSource; 2] = [
    PresetSource {
        setting: &RUN_STATE_DURABILITY,
        values: run::durability::durability_preset,
    },
    PresetSource {
        setting: &foxhound::continuous::CRAWL_CONTINUOUS_PRESET,
        values: foxhound::continuous::continuous_preset,
    },
];

/// Settings combining into the analysis budget's derived concurrency figure and
/// rendered-document limit rule (spec #2194; #3247, #3250), exposed here so
/// core engine crates read them without naming the `foxhound` module (ADR 0087).
#[derive(Clone, Copy)]
pub struct AnalysisBudgetRule {
    /// `crawl.analysis.budget_scope`.
    pub scope: &'static Setting,
    /// Value that counts complete pages waiting for analysis (`"waiting"`).
    pub waiting: &'static str,
    /// Value that enables upfront per-body budgeting (`"all_bodies"`).
    pub all_bodies: &'static str,
    /// `crawl.analysis.max_pending_bytes`.
    pub max_pending_bytes: &'static Setting,
    /// `network.max_body_size`.
    pub max_body_size: &'static Setting,
}

/// The analysis budget rule shared between `config explain` and response limits.
pub const ANALYSIS_BUDGET_RULE: AnalysisBudgetRule = AnalysisBudgetRule {
    scope: &foxhound::crawl::CRAWL_ANALYSIS_BUDGET_SCOPE,
    waiting: foxhound::crawl::BUDGET_SCOPE_WAITING,
    all_bodies: foxhound::crawl::BUDGET_SCOPE_ALL_BODIES,
    max_pending_bytes: &foxhound::crawl::CRAWL_ANALYSIS_MAX_PENDING_BYTES,
    max_body_size: &response_limits::NETWORK_MAX_BODY_SIZE,
};

/// Settings and error definition governing `fetch.strict_http` (Spec #4754 /
/// #4850; ADR 0048), exposed here so core engine and page crates enforce
/// strict HTTP without naming the `foxhound` module (ADR 0087).
#[derive(Clone, Copy)]
pub struct StrictHttpRule {
    /// `fetch.strict_http`.
    pub setting: &'static Setting,
    /// `fetch.tier`.
    pub tier: &'static Setting,
    /// `fetch.tier_race`.
    pub tier_race: &'static Setting,
    /// `fetch.light_browser`.
    pub light_browser: &'static Setting,
    /// `fetch.http_from`.
    pub http_from: &'static Setting,
    /// `session.pool.sources`.
    pub pool_sources: &'static Setting,
    /// `browser_required`.
    pub browser_required: &'static ErrorCodeDefinition,
}

/// The strict HTTP rule shared between core engine/page crates and Foxhound.
pub const STRICT_HTTP_RULE: StrictHttpRule = StrictHttpRule {
    setting: &foxhound::fetch::FETCH_STRICT_HTTP,
    tier: &foxhound::fetch::FETCH_TIER,
    tier_race: &foxhound::fetch::FETCH_TIER_RACE,
    light_browser: &foxhound::fetch::FETCH_LIGHT_BROWSER,
    http_from: &foxhound::fetch::FETCH_HTTP_FROM,
    pool_sources: &foxhound::session_pool::SESSION_POOL_SOURCES,
    browser_required: &foxhound::fetch::BROWSER_REQUIRED,
};

/// Message and serialized [`foxhound::fetch::BrowserRequiredDetails`] for a
/// browser call refused by `fetch.strict_http` (Spec #4754 / #4850; ADR 0087).
///
/// Built inside `goodfetch-protocol` so schema derivation stays compile-time
/// checked without core crates naming `goodfetch_protocol::foxhound`.
#[must_use]
pub fn strict_http_browser_required_details(call: &str) -> (String, Value) {
    let details = foxhound::fetch::BrowserRequiredDetails {
        key: foxhound::fetch::FETCH_STRICT_HTTP.name.to_owned(),
        tier: foxhound::fetch::FetchTier::Http,
        label: None,
        call: call.to_owned(),
        fix: "`fetch.strict_http: false` with `fetch.tier: auto` or `fetch.tier: browser`"
            .to_owned(),
    };
    let message = format!(
        "`fetch.strict_http` prohibits browser work for `{call}`; disable `fetch.strict_http` to allow browser sessions and pages."
    );
    let value = serde_json::to_value(details).unwrap_or_else(|_| json!({}));
    (message, value)
}

/// The operations of `product`'s catalog: Collie's own for Collie, every
/// operation for Foxhound, which contains Collie.
pub fn operations_of(product: Product) -> impl Iterator<Item = &'static Operation> {
    MODULES
        .into_iter()
        .filter(move |entries| product.contains(Product::of_module(entries.defined_in)))
        .flat_map(|entries| entries.operations)
}

/// Every value declared for `label`: its static list, or every
/// [`SharedTypeValue`](crate::catalog::SharedTypeValue) registered for its
/// [`SharedType`] across all Products.
pub fn metric_label_values(label: &MetricLabel) -> Vec<&'static str> {
    match label.values {
        LabelValues::Static(values) => values(),
        LabelValues::SharedType(shared_type) => MODULES
            .into_iter()
            .flat_map(|entries| entries.shared_type_values)
            .filter(|value| value.shared_type == shared_type)
            .map(|value| value.name)
            .collect(),
    }
}

/// The Product that carries the value `name` of `shared_type`, such as the
/// Usage kind `requests`; none for a value neither Product knows, which a
/// newer engine wrote.
pub fn product_of_value(shared_type: SharedType, name: &str) -> Option<Product> {
    MODULES.into_iter().find_map(|entries| {
        entries
            .shared_type_values
            .iter()
            .any(|value| value.shared_type == shared_type && value.name == name)
            .then(|| Product::of_module(entries.defined_in))
    })
}

/// The Product that carries the Hook stage `name`, such as
/// `sample_crawled_page`; none for a stage neither Product knows, which a
/// newer engine wrote (ADRs 0095 and 0096).
pub fn product_of_hook_stage(name: &str) -> Option<Product> {
    MODULES.into_iter().find_map(|entries| {
        entries
            .hook_stages
            .iter()
            .any(|stage| stage.name == name)
            .then(|| Product::of_module(entries.defined_in))
    })
}

/// The Plugin kind (name and Product) chosen by `setting_name`, such as
/// `("fetch", Product::Foxhound)` for `fetch.backend` or
/// `("sink", Product::Foxhound)` for `sinks`; none for a setting that does
/// not choose a Plugin kind (ADR 0096).
pub fn plugin_kind_chosen_by(setting_name: &str) -> Option<(&'static str, Product)> {
    MODULES.into_iter().find_map(|entries| {
        entries
            .plugin_kinds
            .iter()
            .find(|kind| {
                kind.chosen_by
                    .is_some_and(|setting| setting.name == setting_name)
            })
            .map(|kind| (kind.name, Product::of_module(entries.defined_in)))
    })
}

/// A setting's value split by Product (ADR 0095): what an engine of one
/// Product applies, and the part only another Product honours.
#[derive(Clone, Debug, PartialEq)]
pub struct OthersPart {
    /// The value without the other Product's part.
    pub kept: Value,
    /// The other Product's part, laid out as the value is.
    pub theirs: Value,
    /// The first name in that part, which a refusal names.
    pub first: String,
    /// The Product that honours it.
    pub needs: Product,
}

/// The part of `value`, given for a key `setting` of `engine`'s, that only
/// a Product `engine` lacks honours, when it names one: for
/// `notifications.channels`, the events of such a Product each channel
/// names. A name neither Product knows is kept, as a newer engine's (ADR
/// 0079).
pub fn others_part(setting: &Setting, value: &Value, engine: Product) -> Option<OthersPart> {
    if setting.name == mcp::PROFILE.name {
        let name = value.as_str().unwrap_or_default();
        return match product_of_value(SharedType::McpProfile, name) {
            Some(needs) if !engine.contains(needs) => Some(OthersPart {
                kept: (mcp::PROFILE.default)(),
                theirs: value.clone(),
                first: name.to_owned(),
                needs,
            }),
            _ => None,
        };
    }
    if setting.name == plugin::hook::HOOKS.name {
        return hook_others_part(value, engine);
    }
    if setting.name != notifications::NOTIFICATIONS_CHANNELS.name {
        return None;
    }
    let mut kept = value.clone();
    let mut theirs = Map::new();
    let mut first = None;
    for (channel, entry) in kept.as_object_mut().into_iter().flatten() {
        let Some(events) = entry.get_mut("events").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut aside = Vec::new();
        events.retain(|event| {
            let name = event.as_str().unwrap_or_default();
            match product_of_value(SharedType::NotificationEvent, name) {
                Some(needs) if !engine.contains(needs) => {
                    first.get_or_insert_with(|| (name.to_owned(), needs));
                    aside.push(event.clone());
                    false
                }
                _ => true,
            }
        });
        if !aside.is_empty() {
            theirs.insert(channel.clone(), json!({ "events": aside }));
        }
    }
    first.map(|(first, needs)| OthersPart {
        kept,
        theirs: Value::Object(theirs),
        first,
        needs,
    })
}

/// Foxhound-only Hook stages (such as `sample_crawled_page`) and fields
/// (`labels`, `datasets`) on `hooks` entries when read on a Collie engine or
/// checked for a Collie-named Recipe run (ADRs 0088, 0095 and 0096; issue 954).
fn hook_others_part(value: &Value, engine: Product) -> Option<OthersPart> {
    if engine.contains(Product::Foxhound) {
        return None;
    }
    let mut kept = value.clone();
    let mut theirs = Vec::new();
    let mut first = None;
    if let Some(entries) = kept.as_array_mut() {
        entries.retain_mut(|entry| {
            let Some(fields) = entry.as_object_mut() else {
                return true;
            };
            if let Some(stage) = fields.get("stage").and_then(Value::as_str)
                && let Some(needs) = product_of_hook_stage(stage)
                && !engine.contains(needs)
            {
                first.get_or_insert_with(|| (stage.to_owned(), needs));
                theirs.push(entry.clone());
                return false;
            }
            let mut aside = Map::new();
            for field in plugin::hook::HookEntry::FOXHOUND_FIELDS {
                if let Some(removed) = fields.remove(field) {
                    first.get_or_insert_with(|| (field.to_owned(), Product::Foxhound));
                    aside.insert(field.to_owned(), removed);
                }
            }
            if !aside.is_empty() {
                if let Some(name) = fields.get("name").cloned() {
                    aside.insert("name".to_owned(), name);
                }
                theirs.push(Value::Object(aside));
            }
            true
        });
    }
    first.map(|(first, needs)| OthersPart {
        kept,
        theirs: Value::Array(theirs),
        first,
        needs,
    })
}

/// The Error code named `name`, whichever module defines it; none for a
/// code neither Product knows.
pub fn error_code(name: &str) -> Option<&'static ErrorCodeDefinition> {
    MODULES
        .into_iter()
        .flat_map(|entries| entries.error_codes)
        .find(|code| code.name == name)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use schemars::SchemaGenerator;

    use serde_json::json;

    use super::{MODULES, OthersPart, operations_of, others_part, product_of_value};
    use crate::catalog::{Product, SharedType, ValueKind};
    use crate::notifications::{NOTIFICATIONS_CHANNELS, NotificationEvent};

    /// Each Notification event is a value of the catalog's open value
    /// list, of Collie's or Foxhound's; a name neither knows is a newer
    /// engine's (ADRs 0079 and 0095).
    ///
    /// Covers: `story:11-265`, `setting:notifications.channels`
    #[test]
    fn each_notification_event_is_in_the_catalog_with_its_product() {
        let product = |name: &str| product_of_value(SharedType::NotificationEvent, name);

        let collie: Vec<_> = NotificationEvent::COLLIE
            .iter()
            .map(|event| product(event.as_str()))
            .collect();

        assert_eq!(collie, vec![Some(Product::Collie); 18]);
        assert_eq!(
            [
                "records_changed",
                "sink_failed",
                "dataset_schema_changed",
                "run_paused"
            ]
            .map(product),
            [
                Some(Product::Foxhound),
                Some(Product::Foxhound),
                Some(Product::Foxhound),
                None
            ]
        );
    }

    /// A Collie engine sets a channel's Foxhound events apart, naming the
    /// first, and keeps the rest, a newer engine's name included; a
    /// Foxhound engine keeps them all (ADR 0095).
    ///
    /// Covers: `story:11-265`, `setting:notifications.channels`
    #[test]
    fn a_channels_foxhound_events_are_set_apart_on_a_collie_engine() {
        let value = json!({
            "ops": { "events": ["run_failed", "sink_failed", "run_paused"] },
            "pager": { "type": "slack" },
        });

        let collie = others_part(&NOTIFICATIONS_CHANNELS, &value, Product::Collie);
        let foxhound = others_part(&NOTIFICATIONS_CHANNELS, &value, Product::Foxhound);

        assert_eq!(
            collie,
            Some(OthersPart {
                kept: json!({
                    "ops": { "events": ["run_failed", "run_paused"] },
                    "pager": { "type": "slack" },
                }),
                theirs: json!({ "ops": { "events": ["sink_failed"] } }),
                first: "sink_failed".to_owned(),
                needs: Product::Foxhound,
            })
        );
        assert_eq!(foxhound, None);
    }

    /// A Collie engine sets a Hook entry whose stage only Foxhound carries
    /// (`sample_crawled_page`) apart, naming the stage, and keeps Collie's and
    /// newer-engine stages; a Foxhound engine keeps them all (ADRs 0095 and 0096).
    #[test]
    fn a_hooks_foxhound_stage_is_set_apart_on_a_collie_engine() {
        use crate::plugin::hook::HOOKS;

        let value = json!([
            { "name": "ok", "stage": "before_navigation", "plugin": "nav" },
            { "name": "crawl-only", "stage": "sample_crawled_page", "plugin": "p" },
            { "name": "future", "stage": "future_stage", "plugin": "f" },
        ]);

        let collie = others_part(&HOOKS, &value, Product::Collie);
        let foxhound = others_part(&HOOKS, &value, Product::Foxhound);

        assert_eq!(
            collie,
            Some(OthersPart {
                kept: json!([
                    { "name": "ok", "stage": "before_navigation", "plugin": "nav" },
                    { "name": "future", "stage": "future_stage", "plugin": "f" },
                ]),
                theirs: json!([
                    { "name": "crawl-only", "stage": "sample_crawled_page", "plugin": "p" },
                ]),
                first: "sample_crawled_page".to_owned(),
                needs: Product::Foxhound,
            })
        );
        assert_eq!(foxhound, None);
    }

    /// Settings that choose a Plugin kind report that kind and its Product;
    /// non-plugin Foxhound settings such as `crawl.max_requests` report none
    /// (ADR 0096).
    #[test]
    fn plugin_kind_chosen_by_identifies_foxhound_plugin_settings() {
        use super::plugin_kind_chosen_by;

        assert_eq!(
            plugin_kind_chosen_by("fetch.backend"),
            Some(("fetch", Product::Foxhound))
        );
        assert_eq!(
            plugin_kind_chosen_by("sinks"),
            Some(("sink", Product::Foxhound))
        );
        assert_eq!(
            plugin_kind_chosen_by("browser.backend"),
            Some(("browser", Product::Collie))
        );
        assert_eq!(plugin_kind_chosen_by("crawl.max_requests"), None);
    }

    /// Adds to `found` the path of each module under `folder`, the module
    /// `module`, that defines `pub const ENTRIES`, as `module_path!()`
    /// writes it without the crate's name.
    #[expect(
        clippy::disallowed_methods,
        reason = "a synchronous unit test reads the crate's own source; no async worker runs"
    )]
    fn modules_defining_entries(folder: &Path, module: &str, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let inner = if module.is_empty() {
                name.to_owned()
            } else {
                format!("{module}::{name}")
            };
            if path.is_dir() {
                modules_defining_entries(&path, &inner, found);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && std::fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .any(|line| line.starts_with("pub const ENTRIES: Entries"))
            {
                found.insert(inner);
            }
        }
    }

    /// A module that defines `ENTRIES` and is not in `MODULES` would leave
    /// the catalog, and every SDK, without a word: each is listed, once.
    #[test]
    fn every_module_that_defines_entries_is_listed_once() {
        let mut defining = BTreeSet::new();
        modules_defining_entries(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            "",
            &mut defining,
        );
        let crate_name = concat!(env!("CARGO_CRATE_NAME"), "::");
        let listed: Vec<String> = MODULES
            .iter()
            .map(|entries| entries.defined_in.replacen(crate_name, "", 1))
            .collect();

        assert_eq!(
            (
                listed.iter().cloned().collect::<BTreeSet<_>>(),
                listed.len()
            ),
            (defining.clone(), defining.len())
        );
    }

    /// A call's own `timeout` sets one Duration setting for that call alone,
    /// which its `setting` keyword names: the setting the engine's refusal
    /// of `0` and an SDK's refusal before sending name in their `limit`
    /// (ADR 0080).
    ///
    /// Covers: `story:11-42`
    #[test]
    fn each_calls_own_timeout_names_the_duration_setting_it_sets() {
        let durations: BTreeSet<&str> = MODULES
            .iter()
            .flat_map(|entries| entries.settings)
            .filter(|setting| setting.kind == ValueKind::Duration)
            .map(|setting| setting.name)
            .collect();
        let mut generator = SchemaGenerator::default();
        let mut named = Vec::new();
        for operation in MODULES.iter().flat_map(|entries| entries.operations) {
            let reference = (operation.params)(&mut generator);
            let params = reference
                .get("$ref")
                .and_then(|reference| reference.as_str())
                .and_then(|reference| reference.rsplit('/').next())
                .and_then(|name| generator.definitions().get(name))
                .cloned()
                .unwrap_or_else(|| reference.to_value());
            if let Some(timeout) = params.pointer("/properties/timeout") {
                named.push((
                    operation.name,
                    timeout["setting"]
                        .as_str()
                        .filter(|setting| durations.contains(setting))
                        .map(str::to_owned),
                ));
            }
        }

        assert_eq!(
            named
                .iter()
                .find(|(name, _)| *name == "page.goto")
                .map(|(_, setting)| setting.as_deref()),
            Some(Some("timeout.navigation"))
        );
        assert_eq!(
            named
                .iter()
                .filter(|(_, setting)| setting.is_none())
                .collect::<Vec<_>>(),
            Vec::<&(&str, Option<String>)>::new()
        );
    }

    /// Collie's operations, in the catalog's order.
    const COLLIE: [&str; 211] = [
        "document.convert",
        "connection.set_log_level",
        "daemon.status",
        "daemon.stop",
        "daemon.health",
        "daemon.setup",
        "cache.stats",
        "cache.clear",
        "cache.verify",
        "certs.list",
        "certs.accept",
        "certs.forget",
        "engine.info",
        "events.subscribe",
        "needs_you.list",
        "needs_you.dismiss",
        "needs_you.allow_consent_domain",
        "needs_you.remove_refetch_domain",
        "needs_you.deny_wall_domain",
        "notification.subscribe",
        "notification.unsubscribe",
        "run.new_page",
        "run.new_session",
        "session.new_page",
        "session.close",
        "page.goto",
        "page.reload",
        "page.go_back",
        "page.go_forward",
        "page.content",
        "page.formats",
        "page.read",
        "page.locate_text",
        "page.suggest_related",
        "page.aria_snapshot",
        "page.body",
        "locator.click",
        "locator.fill",
        "locator.press",
        "locator.dblclick",
        "locator.tap",
        "locator.hover",
        "locator.check",
        "locator.uncheck",
        "locator.set_checked",
        "locator.drag_to",
        "locator.clear",
        "locator.press_sequentially",
        "locator.select_option",
        "locator.select_text",
        "locator.set_input_files",
        "locator.focus",
        "locator.blur",
        "locator.scroll_into_view_if_needed",
        "locator.is_visible",
        "locator.is_hidden",
        "locator.count",
        "locator.text_content",
        "locator.inner_text",
        "locator.inner_html",
        "locator.input_value",
        "locator.get_attribute",
        "locator.bounding_box",
        "locator.is_enabled",
        "locator.is_disabled",
        "locator.is_checked",
        "locator.is_editable",
        "locator.all_text_contents",
        "locator.all_inner_texts",
        "locator.aria_snapshot",
        "page.keyboard.down",
        "page.keyboard.up",
        "page.keyboard.press",
        "page.keyboard.type",
        "page.keyboard.insert_text",
        "page.mouse.move",
        "page.mouse.down",
        "page.mouse.up",
        "page.mouse.click",
        "page.mouse.dblclick",
        "page.mouse.wheel",
        "page.touchscreen.tap",
        "page.route",
        "session.route",
        "route.continue",
        "route.fallback",
        "route.fulfill",
        "route.abort",
        "route.fetch",
        "page.on",
        "response.body",
        "page.wait_for_request_finished",
        "page.request",
        "page.on_dialog",
        "dialog.accept",
        "dialog.dismiss",
        "page.add_locator_handler",
        "session.on",
        "session.pages",
        "page.close",
        "page.evaluate",
        "locator.evaluate",
        "locator.evaluate_all",
        "locator.scroll_collect",
        "page.add_init_script",
        "page.wait_for_url",
        "page.wait_for_request",
        "page.wait_for_response",
        "page.wait_for_load_state",
        "page.wait_for_function",
        "locator.wait_for_function",
        "locator.wait_for",
        "locator.wait_for_count",
        "page.pause",
        "page.pause_answer",
        "human_pause.answer",
        "needs_you.answer_approval",
        "session.save_identity",
        "session.cookies",
        "session.add_cookies",
        "session.clear_cookies",
        "page.local_storage",
        "page.session_storage",
        "session.on_login",
        "page.new_cdp_session",
        "cdp_session.send",
        "cdp_session.close",
        "cdp_session.on",
        "page.lend",
        "cdp_endpoint.close",
        "run.borrow",
        "run.upload_file",
        "file_chooser.set_files",
        "identity.list",
        "identity.import",
        "identity.delete",
        "identity.export",
        "identity.export_storage_state",
        "signing_key.create",
        "signing_key.directory",
        "session.focus_window",
        "session.grant_live_view",
        "session.revoke_live_view",
        "run.start",
        "run.started_as",
        "run.finish",
        "run.stop",
        "run.abort",
        "run.usage",
        "run.set_progress_message",
        "run.discard",
        "run.progress",
        "run.report",
        "run.list",
        "recipe.start",
        "catalog_run.start",
        "recording.save_as",
        "recording.report_write_failure",
        "run.checkpoint",
        "run.pause",
        "run.migrate",
        "run.resume",
        "checkpoint.save_as",
        "checkpoint.stream",
        "run.trace",
        "trace.save_as",
        "trace.stream",
        "run.timeline",
        "trace.step_artifact",
        "key_value_store.get",
        "key_value_store.set",
        "key_value_store.get_bytes",
        "key_value_store.set_bytes",
        "key_value_store.delete",
        "key_value_store.keys",
        "effect.open",
        "effect.close",
        "download.save_as",
        "run.downloads",
        "audit.export",
        "audit.verify",
        "sample.echo",
        "schedule.create",
        "schedule.list",
        "schedule.get",
        "schedule.preview",
        "schedule.info",
        "schedule.delete",
        "config.explain",
        "config.policy_read",
        "config.policy_write",
        "config.user_write",
        "usage.list",
        "usage.set",
        "usage.raise",
        "plugin.add",
        "group.init",
        "group.token",
        "group.join",
        "group.leave",
        "group.revoke",
        "group.lead",
        "group.backup",
        "group.promote",
        "group.demote",
        "plugin.search",
        "plugin.index_import",
        "plugin.list",
        "plugin.remove",
        "plugin.setup",
        "plugin.update",
    ];

    #[test]
    fn foxhounds_catalog_holds_collies_and_its_own_operations() {
        let collie: Vec<&str> = operations_of(Product::Collie).map(|op| op.name).collect();
        let foxhound: Vec<&str> = operations_of(Product::Foxhound).map(|op| op.name).collect();

        assert_eq!(collie, COLLIE);
        assert_eq!(
            foxhound,
            [
                &COLLIE[..],
                &[
                    "sample.crawl",
                    "crawl.start",
                    "crawl.serve",
                    "crawl_request.kept_response",
                    "crawl_request.kept_responses",
                    "crawl.read",
                    "crawl.map",
                    "batch.start",
                    "batch.append",
                    "batch.deliver",
                    "batch.snapshot",
                    "batch.retry",
                    "run.seeds",
                    "run.add_seed",
                    "run.add_seeds",
                    "crawl_request.enqueue",
                    "crawl_request.links",
                    "crawl_request.enqueue_links",
                    "crawl_request.enqueue_links_by_clicking_elements",
                    "crawl_request.push",
                    "run.records",
                    "dataset.list",
                    "dataset.page",
                    "run.export",
                    "export.save_as",
                    "export.stream",
                    "run.export_static",
                    "static_export.save_as",
                    "run.outcomes",
                    "run.failed_requests",
                    "run.retry_failed",
                    "run.rejected_records",
                    "run.report_so_far",
                    "crawl.run_handler",
                    "crawl.run_hook",
                    "sink.probe",
                    "sink.list",
                    "sink.deliver",
                    "dataset.query",
                    "dataset.search",
                    "record.search",
                    "dataset.erase",
                    "run.erase",
                    "run.compare_quality",
                ],
            ]
            .concat()
        );
    }

    /// Response recording is strictly a per-Run option, never a Schedule,
    /// Watch, setting, project-file or deployment-environment option
    /// (ADR 0105; issue 1291).
    /// Covers: `story:11-158`, `story:11-162`
    #[test]
    fn recording_is_absent_from_schedule_settings_project_file_and_env() {
        let schedule_schema =
            serde_json::to_value(schemars::schema_for!(crate::schedule::ScheduleDefinition))
                .unwrap();
        assert!(
            schedule_schema["properties"].get("recording").is_none(),
            "ScheduleDefinition must not expose `recording`"
        );

        let project_schema =
            serde_json::to_value(schemars::schema_for!(crate::settings::ProjectSettings)).unwrap();
        let project_text = serde_json::to_string(&project_schema).unwrap();
        assert!(
            !project_text.contains("\"recording\""),
            "ProjectSettings must not expose `recording`"
        );

        let mut generator = schemars::SchemaGenerator::default();
        for entries in MODULES {
            for setting in entries.settings {
                assert!(
                    !setting.name.contains("recording"),
                    "catalog setting `{}` must not configure Response recording",
                    setting.name
                );
            }
            for op in entries.operations {
                if op.name.starts_with("watch.") || op.name.starts_with("schedule.") {
                    let params_schema =
                        serde_json::to_string(&(op.params)(&mut generator)).unwrap();
                    assert!(
                        !params_schema.contains("\"recording\""),
                        "operation `{}` must not accept Response recording",
                        op.name
                    );
                }
            }
        }

        for var in crate::settings::DEPLOYMENT_VARIABLES {
            assert!(
                !var.to_ascii_lowercase().contains("recording"),
                "deployment variable `{var}` must not configure Response recording"
            );
        }
    }
}
