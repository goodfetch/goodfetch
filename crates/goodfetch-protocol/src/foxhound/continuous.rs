//! Continuous crawl and Revisit settings and types (ADR 0139; spec #1836).
//!
//! A crawl sets `crawl.continuous.enabled` to keep running when its Frontier
//! empties and revisit each URL according to its Label's `revisit.policy`.
//!
//! Size: one catalog module, flat declarations of the Continuous crawl and
//! Revisit settings, yielding rules, and policy value shapes.

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, ProtocolVersion, Setting, SettingJson,
    ValueKind, ValueShape, Yielding, shape_json,
};
use crate::foxhound::crawl::CRAWL_KEEP_ALIVE;
use crate::run::durability::PresetValue;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

fn no() -> Value {
    Value::Bool(false)
}

fn yes() -> Value {
    Value::Bool(true)
}

/// Default initial interval for `revisit.policy: adaptive` and `estimated`: 1 day (ADR 0139).
pub const REVISIT_DEFAULT_INITIAL_MS: u64 = 86_400_000;
/// Default minimum interval for `revisit.policy: adaptive` and `estimated`: 1 hour (ADR 0139).
pub const REVISIT_DEFAULT_MIN_MS: u64 = 3_600_000;
/// Default maximum interval for `revisit.policy: adaptive` and `estimated`: 30 days (ADR 0139).
pub const REVISIT_DEFAULT_MAX_MS: u64 = 2_592_000_000;
/// Default shrink rate on change for `revisit.policy: adaptive` (ADR 0139).
pub const REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED: f64 = 0.5;
/// Default growth rate on unchanged for `revisit.policy: adaptive` (ADR 0139).
pub const REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED: f64 = 0.5;
/// Default target freshness for `revisit.policy: estimated` (ADR 0139).
pub const REVISIT_ESTIMATED_DEFAULT_TARGET_FRESHNESS: f64 = 0.9;

const fn default_revisit_initial() -> u64 {
    REVISIT_DEFAULT_INITIAL_MS
}

const fn default_revisit_min() -> u64 {
    REVISIT_DEFAULT_MIN_MS
}

const fn default_revisit_max() -> u64 {
    REVISIT_DEFAULT_MAX_MS
}

const fn default_rate_changed() -> f64 {
    REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED
}

const fn default_rate_unchanged() -> f64 {
    REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED
}

const fn default_target_freshness() -> f64 {
    REVISIT_ESTIMATED_DEFAULT_TARGET_FRESHNESS
}

/// Default minimum interval for `crawl.syndication.revisit` (`entry_rate`, with validators): 15 minutes (ADR 0139).
pub const SYNDICATION_DEFAULT_MIN_MS: u64 = 900_000;
/// Default minimum interval for `entry_rate` when a syndication source sends no validators: 1 hour (ADR 0139).
pub const SYNDICATION_NO_VALIDATORS_MIN_MS: u64 = 3_600_000;
/// Default maximum interval for `crawl.syndication.revisit` (`entry_rate`): 24 hours (ADR 0139).
pub const SYNDICATION_DEFAULT_MAX_MS: u64 = 86_400_000;

const fn default_entry_rate_min() -> u64 {
    SYNDICATION_DEFAULT_MIN_MS
}

const fn default_entry_rate_max() -> u64 {
    SYNDICATION_DEFAULT_MAX_MS
}

fn entry_rate_default_policy() -> Value {
    json!({
        "kind": "entry_rate",
        "min": SYNDICATION_DEFAULT_MIN_MS,
        "max": SYNDICATION_DEFAULT_MAX_MS,
    })
}

/// Default initial interval for `crawl.sitemap.news_revisit`: 1 hour (ADR 0139).
pub const SITEMAP_NEWS_DEFAULT_INITIAL_MS: u64 = 3_600_000;
/// Default minimum interval for `crawl.sitemap.news_revisit`: 15 minutes (ADR 0139).
pub const SITEMAP_NEWS_DEFAULT_MIN_MS: u64 = 900_000;
/// Default maximum interval for `crawl.sitemap.news_revisit`: 24 hours (ADR 0139).
pub const SITEMAP_NEWS_DEFAULT_MAX_MS: u64 = 86_400_000;
/// Default `crawl.continuous.max_entry_age`: 30 days (CC-NEWS's rule, ADR 0139).
pub const CONTINUOUS_DEFAULT_MAX_ENTRY_AGE_MS: u64 = 2_592_000_000;

fn adaptive_default_policy() -> Value {
    json!({
        "kind": "adaptive",
        "initial": REVISIT_DEFAULT_INITIAL_MS,
        "min": REVISIT_DEFAULT_MIN_MS,
        "max": REVISIT_DEFAULT_MAX_MS,
        "rate_changed": REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED,
        "rate_unchanged": REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED,
    })
}

fn sitemap_news_default_policy() -> Value {
    json!({
        "kind": "adaptive",
        "initial": SITEMAP_NEWS_DEFAULT_INITIAL_MS,
        "min": SITEMAP_NEWS_DEFAULT_MIN_MS,
        "max": SITEMAP_NEWS_DEFAULT_MAX_MS,
        "rate_changed": REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED,
        "rate_unchanged": REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED,
    })
}

fn default_max_entry_age() -> Value {
    json!(CONTINUOUS_DEFAULT_MAX_ENTRY_AGE_MS)
}

fn conditional_signature() -> Value {
    Value::String("conditional+signature".to_owned())
}

fn skip_unchanged() -> Value {
    Value::String("skip".to_owned())
}

fn default_revisit_order() -> Value {
    json!(["sources", "first_visits", "revisits"])
}

fn default_revisit_domain_share() -> Value {
    json!(0.5)
}

fn default_revisit_on_error() -> Value {
    json!(7_200_000)
}

fn default_revisit_gone_after() -> Value {
    json!(1)
}

/// One kind of work a domain's turn orders in a Continuous crawl
/// (`crawl.revisit.order`, ADR 0004, ADR 0139).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RevisitOrderKind {
    /// Due source reads (sitemaps, syndication feeds).
    Sources,
    /// First visits of discovered URLs.
    FirstVisits,
    /// Due page revisits.
    Revisits,
}

impl RevisitOrderKind {
    /// Its wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sources => "sources",
            Self::FirstVisits => "first_visits",
            Self::Revisits => "revisits",
        }
    }
}

/// The order a domain's turn picks among sources, first visits and revisits
/// (`crawl.revisit.order`, ADR 0004, ADR 0139): a permutation of all three
/// [`RevisitOrderKind`] variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<RevisitOrderKind>", into = "Vec<RevisitOrderKind>")]
pub struct RevisitOrder([RevisitOrderKind; 3]);

/// An invalid [`RevisitOrder`] (not a permutation of all three kinds).
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "`crawl.revisit.order` must list each of `sources`, `first_visits`, `revisits` exactly once"
)]
pub struct InvalidRevisitOrder;

impl Default for RevisitOrder {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl RevisitOrder {
    /// The default turn order: `sources`, `first_visits`, `revisits`.
    pub const DEFAULT: Self = Self([
        RevisitOrderKind::Sources,
        RevisitOrderKind::FirstVisits,
        RevisitOrderKind::Revisits,
    ]);

    /// Builds a [`RevisitOrder`] from `kinds`, requiring all three distinct kinds.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidRevisitOrder`] when `kinds` does not contain each of
    /// `sources`, `first_visits`, and `revisits` exactly once.
    pub fn new(kinds: [RevisitOrderKind; 3]) -> Result<Self, InvalidRevisitOrder> {
        if kinds[0] != kinds[1] && kinds[0] != kinds[2] && kinds[1] != kinds[2] {
            Ok(Self(kinds))
        } else {
            Err(InvalidRevisitOrder)
        }
    }

    /// The three kinds in priority order.
    #[must_use]
    pub const fn kinds(self) -> [RevisitOrderKind; 3] {
        self.0
    }

    /// Parses a [`RevisitOrder`] from a JSON setting value.
    ///
    /// # Errors
    ///
    /// Returns a reason string when `value` is not a permutation of the three kinds.
    pub fn read(value: &Value) -> Result<Self, String> {
        serde_json::from_value::<Self>(value.clone()).map_err(|error| {
            format!(
                "`crawl.revisit.order` must be a list of `sources`, `first_visits`, `revisits` each once: {error}"
            )
        })
    }
}

impl TryFrom<Vec<RevisitOrderKind>> for RevisitOrder {
    type Error = InvalidRevisitOrder;

    fn try_from(kinds: Vec<RevisitOrderKind>) -> Result<Self, Self::Error> {
        let array: [RevisitOrderKind; 3] = kinds.try_into().map_err(|_| InvalidRevisitOrder)?;
        Self::new(array)
    }
}

impl From<RevisitOrder> for Vec<RevisitOrderKind> {
    fn from(order: RevisitOrder) -> Self {
        order.0.to_vec()
    }
}

impl SettingJson for RevisitOrder {
    fn into_setting_json(self) -> Value {
        shape_json(self)
    }
}

/// `crawl.revisit.order`'s values: a [`RevisitOrder`].
pub const REVISIT_ORDER_SHAPE: ValueShape = ValueShape {
    name: "RevisitOrder",
    check: |value| RevisitOrder::read(value).map(drop),
    schema: || {
        json!({
            "type": "array",
            "items": {
                "type": "string",
                "enum": ["sources", "first_visits", "revisits"]
            }
        })
    },
    examples: || {
        vec![
            json!(["sources", "first_visits", "revisits"]),
            json!(["revisits", "first_visits", "sources"]),
        ]
    },
};

/// Maximum share of a domain's starts revisits may take while first visits
/// wait (`crawl.revisit.domain_share`, ADR 0004, ADR 0139): a finite number
/// in `0.0..=1.0`, defaulting to `0.5`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct RevisitDomainShare(f64);

/// A number outside `[0.0, 1.0]` for [`RevisitDomainShare`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[error("`{0}` is not a finite share between 0.0 and 1.0")]
pub struct InvalidRevisitDomainShare(pub f64);

impl Default for RevisitDomainShare {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl RevisitDomainShare {
    /// The default share: `0.5` (at most half of a domain's starts).
    pub const DEFAULT: Self = Self(0.5);

    /// Validates `share` as a finite number in `0.0..=1.0`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidRevisitDomainShare`] when `share` is not finite or
    /// outside `0.0..=1.0`.
    pub fn new(share: f64) -> Result<Self, InvalidRevisitDomainShare> {
        if share.is_finite() && (0.0..=1.0).contains(&share) {
            Ok(Self(share))
        } else {
            Err(InvalidRevisitDomainShare(share))
        }
    }

    /// The numeric share in `0.0..=1.0`.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }

    /// Parses a [`RevisitDomainShare`] from a JSON setting value.
    ///
    /// # Errors
    ///
    /// Returns a reason string when `value` is not a finite number in `0.0..=1.0`.
    pub fn read(value: &Value) -> Result<Self, String> {
        let Some(number) = value.as_f64() else {
            return Err(format!(
                "`crawl.revisit.domain_share` must be a number between 0 and 1, found `{value}`"
            ));
        };
        Self::new(number).map_err(|error| error.to_string())
    }
}

impl TryFrom<f64> for RevisitDomainShare {
    type Error = InvalidRevisitDomainShare;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<RevisitDomainShare> for f64 {
    fn from(share: RevisitDomainShare) -> Self {
        share.0
    }
}

impl SettingJson for RevisitDomainShare {
    fn into_setting_json(self) -> Value {
        shape_json(self)
    }
}

/// `crawl.revisit.domain_share`'s values: a [`RevisitDomainShare`].
pub const REVISIT_DOMAIN_SHARE_SHAPE: ValueShape = ValueShape {
    name: "RevisitDomainShare",
    check: |value| RevisitDomainShare::read(value).map(drop),
    schema: || {
        json!({
            "type": "number",
            "minimum": 0.0,
            "maximum": 1.0
        })
    },
    examples: || vec![json!(0.5), json!(0.25)],
};

/// The values `revisit.change_check` takes (ADR 0139).
pub const REVISIT_CHANGE_CHECK_VALUES: &[&str] =
    &["conditional+signature", "conditional", "signature", "none"];

/// How a Continuous crawl checks whether a revisited URL changed
/// (`revisit.change_check`, ADR 0139).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum RevisitChangeCheck {
    /// Send `If-None-Match` / `If-Modified-Since`; a 304 means unchanged,
    /// otherwise the Page signature decides.
    #[default]
    #[serde(rename = "conditional+signature")]
    ConditionalSignature,
    /// Send `If-None-Match` / `If-Modified-Since`; every 200 counts as changed.
    #[serde(rename = "conditional")]
    Conditional,
    /// Send no validators; compare the Page signature.
    #[serde(rename = "signature")]
    Signature,
    /// Send no validators and skip signature comparison; every revisit counts as changed.
    #[serde(rename = "none")]
    None,
}

impl RevisitChangeCheck {
    /// Its wire and setting name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConditionalSignature => "conditional+signature",
            Self::Conditional => "conditional",
            Self::Signature => "signature",
            Self::None => "none",
        }
    }

    /// Parses a [`RevisitChangeCheck`] from a setting string.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "conditional+signature" => Some(Self::ConditionalSignature),
            "conditional" => Some(Self::Conditional),
            "signature" => Some(Self::Signature),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    /// Parses a [`RevisitChangeCheck`] from a JSON setting value.
    #[must_use]
    pub fn read(value: &Value) -> Option<Self> {
        value.as_str().and_then(Self::named)
    }

    /// Whether this mode sends conditional request validators on document tiers.
    #[must_use]
    pub const fn uses_conditional(self) -> bool {
        matches!(self, Self::ConditionalSignature | Self::Conditional)
    }

    /// Whether this mode compares the Page signature on a 200 response.
    #[must_use]
    pub const fn uses_signature(self) -> bool {
        matches!(self, Self::ConditionalSignature | Self::Signature)
    }
}

/// The values `revisit.on_unchanged` takes (ADR 0139).
pub const REVISIT_ON_UNCHANGED_VALUES: &[&str] = &["skip", "handler"];

/// What a Continuous crawl does when a revisit finds the page unchanged
/// (`revisit.on_unchanged`, ADR 0139).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RevisitOnUnchanged {
    /// Run no handler, push no Record, and end the revisit `unchanged`.
    #[default]
    Skip,
    /// Run the handler anyway.
    Handler,
}

impl RevisitOnUnchanged {
    /// Its wire and setting name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Handler => "handler",
        }
    }

    /// Parses a [`RevisitOnUnchanged`] from a setting string.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "skip" => Some(Self::Skip),
            "handler" => Some(Self::Handler),
            _ => None,
        }
    }

    /// Parses a [`RevisitOnUnchanged`] from a JSON setting value.
    #[must_use]
    pub fn read(value: &Value) -> Option<Self> {
        value.as_str().and_then(Self::named)
    }
}

/// How a Continuous crawl schedules revisits of a URL (`revisit.policy`, ADR 0139).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RevisitPolicy {
    /// Never revisit the URL after its first visit, such as articles.
    Never,
    /// Revisit at a fixed interval, in whole milliseconds (at least 1).
    Every {
        /// Interval between revisits in milliseconds (at least 1).
        #[schemars(extend("arrived_in" = "0.1"))]
        interval: u64,
    },
    /// Multiplicative adaptive schedule (Nutch / `StormCrawler`, ADR 0139):
    /// shrinks by `rate_changed` after a change and grows by `rate_unchanged`
    /// after none, clamped to `[min, max]`. Default for pages.
    Adaptive {
        /// Initial revisit interval in milliseconds (default: 1 day).
        #[serde(default = "default_revisit_initial")]
        #[schemars(extend("arrived_in" = "0.1"))]
        initial: u64,
        /// Minimum revisit interval in milliseconds (default: 1 hour).
        #[serde(default = "default_revisit_min")]
        #[schemars(extend("arrived_in" = "0.1"))]
        min: u64,
        /// Maximum revisit interval in milliseconds (default: 30 days).
        #[serde(default = "default_revisit_max")]
        #[schemars(extend("arrived_in" = "0.1"))]
        max: u64,
        /// Fractional shrink applied after a changed visit, in `(0, 1]` (default: 0.5).
        #[serde(default = "default_rate_changed")]
        #[schemars(extend("arrived_in" = "0.1"))]
        rate_changed: f64,
        /// Fractional growth applied after an unchanged visit, in `(0, 1]` (default: 0.5).
        #[serde(default = "default_rate_unchanged")]
        #[schemars(extend("arrived_in" = "0.1"))]
        rate_unchanged: f64,
    },
    /// Change-rate estimator schedule (Cho and Garcia-Molina, ADR 0139):
    /// estimates change rate from visits and changes starting from a prior of
    /// two intervals of `initial`, and schedules to reach `target_freshness`,
    /// clamped to `[min, max]`.
    Estimated {
        /// Prior interval in milliseconds (default: 1 day).
        #[serde(default = "default_revisit_initial")]
        #[schemars(extend("arrived_in" = "0.1"))]
        initial: u64,
        /// Minimum revisit interval in milliseconds (default: 1 hour).
        #[serde(default = "default_revisit_min")]
        #[schemars(extend("arrived_in" = "0.1"))]
        min: u64,
        /// Maximum revisit interval in milliseconds (default: 30 days).
        #[serde(default = "default_revisit_max")]
        #[schemars(extend("arrived_in" = "0.1"))]
        max: u64,
        /// Target expected freshness, strictly in `(0, 1)` (default: 0.9).
        #[serde(default = "default_target_freshness")]
        #[schemars(extend("arrived_in" = "0.1"))]
        target_freshness: f64,
    },
    /// Entry-rate schedule for syndication sources (ADR 0139): one week
    /// divided by the source's new entries per week, clamped to `[min, max]`
    /// with validators and `[max(min, 1 hour), max]` without.
    EntryRate {
        /// Minimum revisit interval in milliseconds when the source returns
        /// validators (default: 15 minutes).
        #[serde(default = "default_entry_rate_min")]
        #[schemars(extend("arrived_in" = "0.1"))]
        min: u64,
        /// Maximum revisit interval in milliseconds (default: 24 hours).
        #[serde(default = "default_entry_rate_max")]
        #[schemars(extend("arrived_in" = "0.1"))]
        max: u64,
    },
}

impl SettingJson for RevisitPolicy {
    fn into_setting_json(self) -> Value {
        shape_json(self)
    }
}

impl RevisitPolicy {
    /// Default Revisit policy for pages: `adaptive` with 1 day initial, 1 hour
    /// min, 30 days max, and both rates 0.5 (ADR 0139).
    #[must_use]
    pub const fn default_adaptive() -> Self {
        Self::Adaptive {
            initial: REVISIT_DEFAULT_INITIAL_MS,
            min: REVISIT_DEFAULT_MIN_MS,
            max: REVISIT_DEFAULT_MAX_MS,
            rate_changed: REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED,
            rate_unchanged: REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED,
        }
    }

    /// Default Revisit policy for syndication sources: `entry_rate` with 15
    /// minutes min (1 hour without validators) and 24 hours max (ADR 0139).
    #[must_use]
    pub const fn default_entry_rate() -> Self {
        Self::EntryRate {
            min: SYNDICATION_DEFAULT_MIN_MS,
            max: SYNDICATION_DEFAULT_MAX_MS,
        }
    }

    /// Parses a [`RevisitPolicy`] from a JSON setting value.
    ///
    /// # Errors
    ///
    /// Returns a reason string when `value` is not a valid policy, has a zero
    /// duration, has `min > max`, has a rate outside `(0, 1]`, or has a
    /// `target_freshness` outside `(0, 1)`.
    pub fn read(value: &Value) -> Result<Self, String> {
        let policy: Self = serde_json::from_value(value.clone()).map_err(|error| {
            format!(
                "`revisit.policy` must be `never`, `every`, `adaptive`, `estimated`, or `entry_rate`: {error}"
            )
        })?;
        match policy {
            Self::Never => Ok(policy),
            Self::Every { interval } if interval > 0 => Ok(policy),
            Self::Every { .. } => {
                Err("`revisit.policy` `every` interval must be at least 1 ms".to_owned())
            }
            Self::Adaptive {
                initial,
                min,
                max,
                rate_changed,
                rate_unchanged,
            } => {
                validate_bounds("adaptive", initial, min, max)?;
                if !rate_changed.is_finite() || rate_changed <= 0.0 || rate_changed > 1.0 {
                    return Err(
                        "`revisit.policy` `adaptive.rate_changed` must be in (0, 1]".to_owned()
                    );
                }
                if !rate_unchanged.is_finite() || rate_unchanged <= 0.0 || rate_unchanged > 1.0 {
                    return Err(
                        "`revisit.policy` `adaptive.rate_unchanged` must be in (0, 1]".to_owned(),
                    );
                }
                Ok(policy)
            }
            Self::Estimated {
                initial,
                min,
                max,
                target_freshness,
            } => {
                validate_bounds("estimated", initial, min, max)?;
                if !target_freshness.is_finite()
                    || target_freshness <= 0.0
                    || target_freshness >= 1.0
                {
                    return Err(
                        "`revisit.policy` `estimated.target_freshness` must be in (0, 1)"
                            .to_owned(),
                    );
                }
                Ok(policy)
            }
            Self::EntryRate { min, max } => {
                if min == 0 || max == 0 {
                    return Err(
                        "`revisit.policy` `entry_rate` durations (`min`, `max`) must be at least 1 ms"
                            .to_owned(),
                    );
                }
                if min > max {
                    return Err(format!(
                        "`revisit.policy` `entry_rate` `min` ({min}) must not exceed `max` ({max})"
                    ));
                }
                Ok(policy)
            }
        }
    }
}

fn validate_bounds(kind: &str, initial: u64, min: u64, max: u64) -> Result<(), String> {
    if initial == 0 || min == 0 || max == 0 {
        return Err(format!(
            "`revisit.policy` `{kind}` durations (`initial`, `min`, `max`) must be at least 1 ms"
        ));
    }
    if min > max {
        return Err(format!(
            "`revisit.policy` `{kind}` `min` ({min}) must not exceed `max` ({max})"
        ));
    }
    Ok(())
}

/// `revisit.policy`'s values: a [`RevisitPolicy`].
pub const REVISIT_POLICY_SHAPE: ValueShape = ValueShape {
    name: "RevisitPolicy",
    check: |value| RevisitPolicy::read(value).map(drop),
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<RevisitPolicy>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
    examples: || {
        vec![
            json!({ "kind": "never" }),
            json!({ "kind": "every", "interval": 3_600_000 }),
            adaptive_default_policy(),
            json!({
                "kind": "estimated",
                "initial": REVISIT_DEFAULT_INITIAL_MS,
                "min": REVISIT_DEFAULT_MIN_MS,
                "max": REVISIT_DEFAULT_MAX_MS,
                "target_freshness": REVISIT_ESTIMATED_DEFAULT_TARGET_FRESHNESS,
            }),
            entry_rate_default_policy(),
        ]
    },
};

/// `crawl.continuous.enabled` (ADR 0139).
pub const CRAWL_CONTINUOUS: Setting = Setting {
    name: "crawl.continuous.enabled",
    description: "Whether a crawl's Run is a Continuous crawl (ADR 0139): it stays `running` when its Frontier empties, implies `crawl.keep_alive`, and revisits each URL when due under its Label's `revisit.policy` until `run.finish`, `run.stop`, an abort, a Limit or `timeout.run` ends it. Fixed for the Run's life: a resume that changes it is refused with `setting_not_applicable`. `false` by default.",
    kind: ValueKind::Boolean,
    default: no,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.policy` (ADR 0139).
pub const REVISIT_POLICY: Setting = Setting {
    name: "revisit.policy",
    description: "How a Continuous crawl schedules revisits of each URL, set for the Run or for one of its Labels: `never` for pages read once, `every` for a fixed interval, `adaptive` (the default for pages: initial 1 day, min 1 hour, max 30 days, both rates 0.5) for multiplicative adjustment, or `estimated` (Cho and Garcia-Molina's estimator targeting `target_freshness`). Accepted on a batch crawl, where `config explain` marks it inactive (`yields_to` `crawl.continuous.enabled`).",
    kind: ValueKind::Shape(&REVISIT_POLICY_SHAPE),
    default: adaptive_default_policy,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn any_value(_: &Value) -> bool {
    true
}

fn is_false(value: &Value) -> bool {
    value == &Value::Bool(false)
}

fn is_true(value: &Value) -> bool {
    value == &Value::Bool(true)
}

/// `revisit.policy` yields to `crawl.continuous = false`: a batch crawl does
/// not revisit URLs, so `config explain` marks it inactive (ADR 0139).
pub const REVISIT_POLICY_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_POLICY,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.keep_alive: false` yields to `crawl.continuous = true`: a Continuous
/// crawl always implies `crawl.keep_alive` (ADR 0139).
pub const KEEP_ALIVE_YIELDS_TO_CONTINUOUS: Yielding = Yielding {
    key: &CRAWL_KEEP_ALIVE,
    when: is_false,
    to: &CRAWL_CONTINUOUS,
    to_values: is_true,
    unless: None,
    reason: "a Continuous crawl implies `crawl.keep_alive`",
};

/// `revisit.change_check` (ADR 0139).
pub const REVISIT_CHANGE_CHECK: Setting = Setting {
    name: "revisit.change_check",
    description: "How a Continuous crawl checks whether a revisited URL changed, set for the Run or for one of its Labels: `conditional+signature` (the default) sends `If-None-Match` and `If-Modified-Since`, treating 304 as unchanged and otherwise comparing the Page signature; `conditional` treats every 200 as changed; `signature` sends no validators and compares the Page signature; `none` treats every revisit as changed. A URL last served by a browser tier always uses `signature`. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Choice(REVISIT_CHANGE_CHECK_VALUES),
    default: conditional_signature,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.on_unchanged` (ADR 0139).
pub const REVISIT_ON_UNCHANGED: Setting = Setting {
    name: "revisit.on_unchanged",
    description: "What a Continuous crawl does when a revisit finds the page unchanged, set for the Run or for one of its Labels: `skip` (the default) runs no handler, pushes no Record, and ends the request `unchanged`; `handler` runs the handler anyway. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Choice(REVISIT_ON_UNCHANGED_VALUES),
    default: skip_unchanged,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.change_check` yields to `crawl.continuous = false`.
pub const REVISIT_CHANGE_CHECK_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_CHANGE_CHECK,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.on_unchanged` yields to `crawl.continuous = false`.
pub const REVISIT_ON_UNCHANGED_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_ON_UNCHANGED,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.revisit.order` (ADR 0004, ADR 0139).
pub const CRAWL_REVISIT_ORDER: Setting = Setting {
    name: "crawl.revisit.order",
    description: "Order in which each turn of a domain in a Continuous crawl picks among `sources`, `first_visits` and `revisits`: `[\"sources\", \"first_visits\", \"revisits\"]` by default. Within each kind, ADR 0004's priority and `forefront` order holds. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Shape(&REVISIT_ORDER_SHAPE),
    default: default_revisit_order,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.revisit.domain_share` (ADR 0004, ADR 0139).
pub const CRAWL_REVISIT_DOMAIN_SHARE: Setting = Setting {
    name: "crawl.revisit.domain_share",
    description: "Maximum share of a domain's starts revisits may take while first visits wait on that domain in a Continuous crawl (0.0 to 1.0, `0.5` by default). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Shape(&REVISIT_DOMAIN_SHARE_SHAPE),
    default: default_revisit_domain_share,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.revisit.order` yields to `crawl.continuous = false`.
pub const CRAWL_REVISIT_ORDER_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_REVISIT_ORDER,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.revisit.domain_share` yields to `crawl.continuous = false`.
pub const CRAWL_REVISIT_DOMAIN_SHARE_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_REVISIT_DOMAIN_SHARE,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.on_error` (ADR 0139).
pub const REVISIT_ON_ERROR: Setting = Setting {
    name: "revisit.on_error",
    description: "How long a Continuous crawl waits before revisiting a URL whose revisit fetch failed retryably, in whole milliseconds, set for the Run or for one of its Labels: 2 hours (7,200,000 ms) by default (`StormCrawler`'s `fetchInterval.fetch.error`). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Duration,
    default: default_revisit_on_error,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.gone_after` (ADR 0139).
pub const REVISIT_GONE_AFTER: Setting = Setting {
    name: "revisit.gone_after",
    description: "How many consecutive 404 or 410 revisit responses end a URL `gone` so it is not revisited again, set for the Run or for one of its Labels: 1 by default (at least 1). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::CountFromOne,
    default: default_revisit_gone_after,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.on_error` yields to `crawl.continuous = false`.
pub const REVISIT_ON_ERROR_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_ON_ERROR,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.gone_after` yields to `crawl.continuous = false`.
pub const REVISIT_GONE_AFTER_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_GONE_AFTER,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.site_hints.cache_control` (ADR 0139).
pub const REVISIT_SITE_HINTS_CACHE_CONTROL: Setting = Setting {
    name: "revisit.site_hints.cache_control",
    description: "Whether `Cache-Control: max-age` on a response acts as a floor for the URL's next revisit in a Continuous crawl, set for the Run or for one of its Labels: `true` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.expires` (ADR 0139).
pub const REVISIT_SITE_HINTS_EXPIRES: Setting = Setting {
    name: "revisit.site_hints.expires",
    description: "Whether `Expires` on a response acts as a floor for the URL's next revisit in a Continuous crawl, set for the Run or for one of its Labels: `true` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.retry_after` (ADR 0139).
pub const REVISIT_SITE_HINTS_RETRY_AFTER: Setting = Setting {
    name: "revisit.site_hints.retry_after",
    description: "Whether `Retry-After` on a response acts as a floor for the URL's next revisit in a Continuous crawl, set for the Run or for one of its Labels: `true` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.cache_control` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_CACHE_CONTROL_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_CACHE_CONTROL,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.site_hints.expires` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_EXPIRES_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_EXPIRES,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.site_hints.retry_after` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_RETRY_AFTER_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_RETRY_AFTER,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.site_hints.changefreq` (ADR 0139).
pub const REVISIT_SITE_HINTS_CHANGEFREQ: Setting = Setting {
    name: "revisit.site_hints.changefreq",
    description: "Whether a sitemap entry's `<changefreq>` sets its initial revisit interval in a Continuous crawl, set for the Run or for one of its Labels: `false` by default (search engines ignore it). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: no,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.priority` (ADR 0139).
pub const REVISIT_SITE_HINTS_PRIORITY: Setting = Setting {
    name: "revisit.site_hints.priority",
    description: "Whether a sitemap entry's `<priority>` steers its queue priority in a Continuous crawl, set for the Run or for one of its Labels: `false` by default (search engines ignore it). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: no,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.changefreq` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_CHANGEFREQ_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_CHANGEFREQ,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `revisit.site_hints.priority` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_PRIORITY_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_PRIORITY,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.sitemap.read_lastmod` (ADR 0139).
pub const CRAWL_SITEMAP_READ_LASTMOD: Setting = Setting {
    name: "crawl.sitemap.read_lastmod",
    description: "Whether sitemap reads read `<lastmod>` and the `news:` extension (`<news:publication_date>`) in any crawl: `true` by default.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.sitemap.news_revisit` (ADR 0139).
pub const CRAWL_SITEMAP_NEWS_REVISIT: Setting = Setting {
    name: "crawl.sitemap.news_revisit",
    description: "Revisit policy for Google News sitemaps in a Continuous crawl: `adaptive` (initial 1 hour, 15 minutes to 24 hours) by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Shape(&REVISIT_POLICY_SHAPE),
    default: sitemap_news_default_policy,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.sitemap.revisit` (ADR 0139).
pub const CRAWL_SITEMAP_REVISIT: Setting = Setting {
    name: "crawl.sitemap.revisit",
    description: "Revisit policy for standing sitemaps (other than Google News sitemaps) in a Continuous crawl: `adaptive` (initial 24 hours, 1 hour to 30 days) by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Shape(&REVISIT_POLICY_SHAPE),
    default: adaptive_default_policy,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.continuous.max_entry_age` (ADR 0139).
pub const CRAWL_CONTINUOUS_MAX_ENTRY_AGE: Setting = Setting {
    name: "crawl.continuous.max_entry_age",
    description: "Maximum age of a dated sitemap or syndication entry to admit in a Continuous crawl, in whole milliseconds: 30 days (2,592,000,000 ms, CC-NEWS's rule) by default; `null` turns the bound off. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Duration,
    default: default_max_entry_age,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.sitemap.news_revisit` yields to `crawl.continuous = false`.
pub const CRAWL_SITEMAP_NEWS_REVISIT_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SITEMAP_NEWS_REVISIT,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit sources",
};

/// `crawl.sitemap.revisit` yields to `crawl.continuous = false`.
pub const CRAWL_SITEMAP_REVISIT_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SITEMAP_REVISIT,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit sources",
};

/// `crawl.continuous.max_entry_age` yields to `crawl.continuous = false`.
pub const CRAWL_CONTINUOUS_MAX_ENTRY_AGE_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_CONTINUOUS_MAX_ENTRY_AGE,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not filter standing source entries by age",
};

/// Default `crawl.continuous.retention`: 7 days in milliseconds (ADR 0139).
pub const CONTINUOUS_DEFAULT_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Default `crawl.continuous.merged_kept`: 1,000 URLs per Learned rule (ADR 0139).
pub const CONTINUOUS_DEFAULT_MERGED_KEPT: u64 = 1_000;

fn default_retention() -> Value {
    json!(CONTINUOUS_DEFAULT_RETENTION_MS)
}

fn default_merged_kept() -> Value {
    json!(CONTINUOUS_DEFAULT_MERGED_KEPT)
}

fn none() -> Value {
    Value::Null
}

/// `crawl.continuous.retention` (ADR 0139).
pub const CRAWL_CONTINUOUS_RETENTION: Setting = Setting {
    name: "crawl.continuous.retention",
    description: "How long a Continuous crawl keeps Records in its run file after every Sink has acknowledged them, in whole milliseconds: 7 days (604,800,000 ms) by default. A Record no Sink acknowledged is never removed. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Duration,
    default: default_retention,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.continuous.merged_kept` (ADR 0139).
pub const CRAWL_CONTINUOUS_MERGED_KEPT: Setting = Setting {
    name: "crawl.continuous.merged_kept",
    description: "Maximum number of recent merged URLs kept per Learned rule in a Continuous crawl, beside its total count: 1,000 by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Count,
    default: default_merged_kept,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.continuous.forget_after` (ADR 0139).
pub const CRAWL_CONTINUOUS_FORGET_AFTER: Setting = Setting {
    name: "crawl.continuous.forget_after",
    description: "How long a visited identity not seen by a Continuous crawl is kept before being forgotten, in whole milliseconds: unset (`null`, never forgotten) by default. Once forgotten, a source that names its URL again adds it as new. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Duration,
    default: none,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.continuous.retention` yields to `crawl.continuous = false`.
pub const CRAWL_CONTINUOUS_RETENTION_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_CONTINUOUS_RETENTION,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not prune run-file Records",
};

/// `crawl.continuous.merged_kept` yields to `crawl.continuous = false`.
pub const CRAWL_CONTINUOUS_MERGED_KEPT_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_CONTINUOUS_MERGED_KEPT,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl keeps every merged URL of a Learned rule",
};

/// `crawl.continuous.forget_after` yields to `crawl.continuous = false`.
pub const CRAWL_CONTINUOUS_FORGET_AFTER_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_CONTINUOUS_FORGET_AFTER,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl never forgets visited identities",
};

/// Allowed values of `revisit.site_hints.lastmod` (ADR 0139).
pub const REVISIT_SITE_HINTS_LASTMOD_VALUES: &[&str] = &["learned", "always", "off"];

/// Default `crawl.sitemap.lastmod_trust.min_claims` (spec #1836).
pub const LASTMOD_TRUST_DEFAULT_MIN_CLAIMS: u64 = 10;

/// Default `crawl.sitemap.lastmod_trust.min_precision` (spec #1836).
pub const LASTMOD_TRUST_DEFAULT_MIN_PRECISION: f64 = 0.9;

/// Default `crawl.sitemap.lastmod_trust.window` (spec #1836).
pub const LASTMOD_TRUST_DEFAULT_WINDOW: u64 = 20;

/// How a Label treats sitemap `<lastmod>` claims (`revisit.site_hints.lastmod`,
/// ADR 0139).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LastmodHint {
    /// Trust a host's `<lastmod>` once it has earned trust from confirmed claims.
    #[default]
    Learned,
    /// Always bring revisits forward on `<lastmod>` claims without waiting for trust.
    Always,
    /// Ignore `<lastmod>` claims for this Label.
    Off,
}

impl LastmodHint {
    /// Parses a [`LastmodHint`] from its setting string.
    #[must_use]
    pub fn from_setting(value: &str) -> Self {
        match value {
            "always" => Self::Always,
            "off" => Self::Off,
            _ => Self::Learned,
        }
    }
}

fn default_lastmod_hint() -> Value {
    json!("learned")
}

fn default_lastmod_min_claims() -> Value {
    json!(LASTMOD_TRUST_DEFAULT_MIN_CLAIMS)
}

fn default_lastmod_min_precision() -> Value {
    json!(LASTMOD_TRUST_DEFAULT_MIN_PRECISION)
}

fn default_lastmod_window() -> Value {
    json!(LASTMOD_TRUST_DEFAULT_WINDOW)
}

/// Minimum share of confirmed `<lastmod>` claims in the rolling window
/// (`crawl.sitemap.lastmod_trust.min_precision`, ADR 0139, spec #1836): a
/// finite number in `(0.0, 1.0]`, defaulting to `0.9`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct LastmodTrustMinPrecision(f64);

/// A number outside `(0.0, 1.0]` for [`LastmodTrustMinPrecision`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[error("`{0}` is not a finite precision in (0.0, 1.0]")]
pub struct InvalidLastmodTrustMinPrecision(pub f64);

impl Default for LastmodTrustMinPrecision {
    fn default() -> Self {
        Self(LASTMOD_TRUST_DEFAULT_MIN_PRECISION)
    }
}

impl LastmodTrustMinPrecision {
    /// Validates `precision` as a finite number in `(0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidLastmodTrustMinPrecision`] when `precision` is not
    /// finite or outside `(0.0, 1.0]`.
    pub fn new(precision: f64) -> Result<Self, InvalidLastmodTrustMinPrecision> {
        if precision.is_finite() && precision > 0.0 && precision <= 1.0 {
            Ok(Self(precision))
        } else {
            Err(InvalidLastmodTrustMinPrecision(precision))
        }
    }

    /// The numeric precision in `(0.0, 1.0]`.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for LastmodTrustMinPrecision {
    type Error = InvalidLastmodTrustMinPrecision;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<LastmodTrustMinPrecision> for f64 {
    fn from(value: LastmodTrustMinPrecision) -> Self {
        value.0
    }
}

impl SettingJson for LastmodTrustMinPrecision {
    fn into_setting_json(self) -> Value {
        shape_json(self)
    }
}

/// Validates `crawl.sitemap.lastmod_trust.min_precision`: a finite number in `(0.0, 1.0]`.
pub const LASTMOD_TRUST_MIN_PRECISION_SHAPE: ValueShape = ValueShape {
    name: "LastmodTrustMinPrecision",
    check: |value| {
        let Some(number) = value.as_f64() else {
            return Err(format!(
                "`crawl.sitemap.lastmod_trust.min_precision` must be a number in (0, 1], found `{value}`"
            ));
        };
        LastmodTrustMinPrecision::new(number)
            .map(drop)
            .map_err(|error| error.to_string())
    },
    schema: || {
        json!({
            "type": "number",
            "exclusiveMinimum": 0.0,
            "maximum": 1.0
        })
    },
    examples: || vec![json!(0.9), json!(0.8)],
};

/// `revisit.site_hints.lastmod` (ADR 0139).
pub const REVISIT_SITE_HINTS_LASTMOD: Setting = Setting {
    name: "revisit.site_hints.lastmod",
    description: "How a Continuous crawl treats sitemap `<lastmod>` claims, set for the Run or for one of its Labels: `learned` (the default) trusts a host once its claims earn trust, `always` brings revisits forward without waiting for trust, and `off` ignores `<lastmod>` claims. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Choice(REVISIT_SITE_HINTS_LASTMOD_VALUES),
    default: default_lastmod_hint,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.sitemap.lastmod_trust.min_claims` (ADR 0139, spec #1836).
pub const CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS: Setting = Setting {
    name: "crawl.sitemap.lastmod_trust.min_claims",
    description: "Minimum number of judged `<lastmod>` claims before a host can earn trust in a Continuous crawl: `10` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Count,
    default: default_lastmod_min_claims,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.sitemap.lastmod_trust.min_precision` (ADR 0139, spec #1836).
pub const CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION: Setting = Setting {
    name: "crawl.sitemap.lastmod_trust.min_precision",
    description: "Minimum share of confirmed `<lastmod>` claims in the rolling window required for a host to earn and keep trust in a Continuous crawl, in `(0, 1]`: `0.9` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Shape(&LASTMOD_TRUST_MIN_PRECISION_SHAPE),
    default: default_lastmod_min_precision,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.sitemap.lastmod_trust.window` (ADR 0139, spec #1836).
pub const CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW: Setting = Setting {
    name: "crawl.sitemap.lastmod_trust.window",
    description: "Rolling window size of recent judged `<lastmod>` claims over which a host's precision is measured in a Continuous crawl: `20` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::CountFromOne,
    default: default_lastmod_window,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.lastmod` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_LASTMOD_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_LASTMOD,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.sitemap.lastmod_trust.min_claims` yields to `crawl.continuous = false`.
pub const CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.sitemap.lastmod_trust.min_precision` yields to `crawl.continuous = false`.
pub const CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.sitemap.lastmod_trust.window` yields to `crawl.continuous = false`.
pub const CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit URLs",
};

/// `crawl.syndication.revisit` (ADR 0139).
pub const CRAWL_SYNDICATION_REVISIT: Setting = Setting {
    name: "crawl.syndication.revisit",
    description: "Revisit policy for syndication sources (RSS and Atom feeds) in a Continuous crawl: `entry_rate` (one week divided by new entries per week, clamped to 15 minutes–24 hours with validators and 1 hour–24 hours without) by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Shape(&REVISIT_POLICY_SHAPE),
    default: entry_rate_default_policy,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.syndication.discover` (ADR 0139).
pub const CRAWL_SYNDICATION_DISCOVER: Setting = Setting {
    name: "crawl.syndication.discover",
    description: "Whether pages in scope that link an RSS or Atom feed via `<link rel=\"alternate\" type=\"application/rss+xml|application/atom+xml\">` add that feed as a syndication source. Unset (`null`, the default) is on in a Continuous crawl (`crawl.continuous.enabled: true`) and off elsewhere.",
    kind: ValueKind::Boolean,
    default: none,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.ttl` (ADR 0139).
pub const REVISIT_SITE_HINTS_TTL: Setting = Setting {
    name: "revisit.site_hints.ttl",
    description: "Whether an RSS feed's `<ttl>` element acts as a floor for the source's next revisit in a Continuous crawl: `true` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `revisit.site_hints.sy_update_period` (ADR 0139).
pub const REVISIT_SITE_HINTS_SY_UPDATE_PERIOD: Setting = Setting {
    name: "revisit.site_hints.sy_update_period",
    description: "Whether an RSS feed's `sy:updatePeriod` (and `sy:updateFrequency`) acts as a floor for the source's next revisit in a Continuous crawl: `true` by default. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.syndication.revisit` yields to `crawl.continuous = false`.
pub const CRAWL_SYNDICATION_REVISIT_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SYNDICATION_REVISIT,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit sources",
};

/// `revisit.site_hints.ttl` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_TTL_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_TTL,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit sources",
};

/// `revisit.site_hints.sy_update_period` yields to `crawl.continuous = false`.
pub const REVISIT_SITE_HINTS_SY_UPDATE_PERIOD_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &REVISIT_SITE_HINTS_SY_UPDATE_PERIOD,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not revisit sources",
};

/// Allowed values of `crawl.continuous.preset` (ADR 0139, issue 1875).
pub const CONTINUOUS_PRESET_VALUES: &[&str] = &["custom", "news", "monitoring", "archive"];

/// `archive` preset maximum revisit interval: 90 days in milliseconds (ADR 0139).
pub const ARCHIVE_REVISIT_MAX_MS: u64 = 90 * 24 * 60 * 60 * 1000;

/// `archive` preset retention: 30 days in milliseconds (ADR 0139).
pub const ARCHIVE_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;

fn default_continuous_preset() -> Value {
    Value::String("custom".to_owned())
}

fn never_policy() -> Value {
    json!({ "kind": "never" })
}

fn archive_adaptive_policy() -> Value {
    json!({
        "kind": "adaptive",
        "initial": REVISIT_DEFAULT_INITIAL_MS,
        "min": REVISIT_DEFAULT_INITIAL_MS,
        "max": ARCHIVE_REVISIT_MAX_MS,
        "rate_changed": REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED,
        "rate_unchanged": REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED,
    })
}

fn archive_retention() -> Value {
    json!(ARCHIVE_RETENTION_MS)
}

/// `crawl.continuous.preset` (ADR 0139, issue 1875).
pub const CRAWL_CONTINUOUS_PRESET: Setting = Setting {
    name: "crawl.continuous.preset",
    description: "Named overlay of default values for a Continuous crawl on ADR 0028's layers: `custom` (the default, no overlay), `news`, `monitoring`, or `archive`. Every key a preset sets stays overridable, and `config explain` names the preset as the origin. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Choice(CONTINUOUS_PRESET_VALUES),
    default: default_continuous_preset,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.continuous.preset` yields to `crawl.continuous = false`.
pub const CRAWL_CONTINUOUS_PRESET_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_CONTINUOUS_PRESET,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not use Continuous crawl presets",
};

const fn preset_value(setting: &'static Setting, value: fn() -> Value) -> PresetValue {
    PresetValue { setting, value }
}

const NEWS_PRESET: &[PresetValue] = &[
    preset_value(&REVISIT_POLICY, never_policy),
    preset_value(&CRAWL_SYNDICATION_REVISIT, entry_rate_default_policy),
    preset_value(&CRAWL_SITEMAP_NEWS_REVISIT, sitemap_news_default_policy),
    preset_value(&CRAWL_CONTINUOUS_MAX_ENTRY_AGE, default_max_entry_age),
    preset_value(&CRAWL_SYNDICATION_DISCOVER, yes),
];

const MONITORING_PRESET: &[PresetValue] = &[
    preset_value(&REVISIT_POLICY, adaptive_default_policy),
    preset_value(&REVISIT_ON_UNCHANGED, skip_unchanged),
    preset_value(&CRAWL_SYNDICATION_DISCOVER, no),
];

const ARCHIVE_PRESET: &[PresetValue] = &[
    preset_value(&REVISIT_POLICY, archive_adaptive_policy),
    preset_value(&CRAWL_CONTINUOUS_RETENTION, archive_retention),
];

/// The keys the Continuous crawl preset `name` sets, each with its value
/// (ADR 0139, issue 1875). Empty for `custom` or any unknown name.
#[must_use]
pub fn continuous_preset(name: &str) -> &'static [PresetValue] {
    match name {
        "news" => NEWS_PRESET,
        "monitoring" => MONITORING_PRESET,
        "archive" => ARCHIVE_PRESET,
        _ => &[],
    }
}

/// Allowed values of `crawl.syndication.websub.mode` (ADR 0139, issue 1880).
pub const WEBSUB_MODE_VALUES: &[&str] = &["off", "auto", "on"];

/// Default `crawl.syndication.websub.poll_factor` (`NewsBlur`'s factor, ADR 0139).
pub const WEBSUB_DEFAULT_POLL_FACTOR: u64 = 12;

/// Whether and how a Continuous crawl subscribes to `WebSub` hubs advertised by
/// syndication sources (`crawl.syndication.websub.mode`, ADR 0139, issue 1880).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WebSubMode {
    /// Never subscribe to `WebSub` hubs (default).
    #[default]
    Off,
    /// Subscribe when a public HTTP listener address is configured and hub
    /// verification reaches it; otherwise start with a warning and poll.
    Auto,
    /// Require a public HTTP listener address (refuse start with
    /// `websub_listener_required` when absent) and subscribe to discovered hubs.
    On,
}

impl WebSubMode {
    /// Parses a [`WebSubMode`] from its setting string.
    #[must_use]
    pub fn from_setting(value: &str) -> Self {
        match value {
            "auto" => Self::Auto,
            "on" => Self::On,
            _ => Self::Off,
        }
    }
}

fn default_websub_mode() -> Value {
    Value::String("off".to_owned())
}

fn default_websub_poll_factor() -> Value {
    json!(WEBSUB_DEFAULT_POLL_FACTOR)
}

/// `crawl.syndication.websub.mode` (ADR 0139, issue 1880).
pub const CRAWL_SYNDICATION_WEBSUB_MODE: Setting = Setting {
    name: "crawl.syndication.websub.mode",
    description: "Whether a Continuous crawl subscribes to `WebSub` hubs advertised by syndication sources (`Link: rel=\"hub\"` header or `<link rel=\"hub\">`): `off` (the default), `auto` (starts with a warning when no public HTTP listener address is configured and subscribes only when hub verification succeeds), or `on` (refuses the start with `websub_listener_required` when no public listener address is configured). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Choice(WEBSUB_MODE_VALUES),
    default: default_websub_mode,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.syndication.websub.poll_factor` (ADR 0139, issue 1880).
pub const CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR: Setting = Setting {
    name: "crawl.syndication.websub.poll_factor",
    description: "Factor by which a syndication source's polling interval slows while verified `WebSub` pushes are active: `12` by default (at least 1). A push only brings the source's next read forward and never replaces the read. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::CountFromOne,
    default: default_websub_poll_factor,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.syndication.websub.mode` yields to `crawl.continuous = false`.
pub const CRAWL_SYNDICATION_WEBSUB_MODE_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SYNDICATION_WEBSUB_MODE,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not subscribe to WebSub hubs",
};

/// `crawl.syndication.websub.poll_factor` yields to `crawl.continuous = false`.
pub const CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl does not subscribe to WebSub hubs",
};

/// `websub_listener_required` (ADR 0139, spec #1836, issue 1880).
pub const WEBSUB_LISTENER_REQUIRED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "websub_listener_required",
    description: "A Continuous crawl was started with `crawl.syndication.websub.mode: on` and no public HTTP listener address (`http_listener.public_url`) configured.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Default `sink.reprobe_interval` in a Continuous crawl: 24 hours (ADR 0139, issue 1864).
pub const SINK_DEFAULT_REPROBE_INTERVAL_MS: u64 = 86_400_000;

/// Default `sink.files.rotate_size` in a Continuous crawl: 1 GiB (ADR 0139, issue 1864).
pub const SINK_FILES_DEFAULT_ROTATE_SIZE_BYTES: u64 = 1_073_741_824;

/// Default `sink.files.rotate_after` in a Continuous crawl: 24 hours (ADR 0139, issue 1864).
pub const SINK_FILES_DEFAULT_ROTATE_AFTER_MS: u64 = 86_400_000;

fn default_sink_reprobe_interval() -> Value {
    json!(SINK_DEFAULT_REPROBE_INTERVAL_MS)
}

fn default_sink_files_rotate_size() -> Value {
    json!(SINK_FILES_DEFAULT_ROTATE_SIZE_BYTES)
}

fn default_sink_files_rotate_after() -> Value {
    json!(SINK_FILES_DEFAULT_ROTATE_AFTER_MS)
}

/// `sink.reprobe_interval` (ADR 0139, issue 1864; spelled `sinks.reprobe_interval`
/// in the ADR and nested under `sink` because `sinks` is a map of Sink entries).
pub const SINK_REPROBE_INTERVAL: Setting = Setting {
    name: "sink.reprobe_interval",
    description: "How often a Continuous crawl probes its Sinks again while the Run goes on, in milliseconds: 24 hours (86400000) by default (ADR 0139). A failing reprobe follows `crawl.on_sink_failure` (`continue` marks the Sink failed and keeps collecting; `stop` stops the Run at the next safe point). Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Duration,
    default: default_sink_reprobe_interval,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `sink.files.rotate_size` (ADR 0139, issue 1864).
pub const SINK_FILES_ROTATE_SIZE: Setting = Setting {
    name: "sink.files.rotate_size",
    description: "Maximum size in bytes of a Files-mode Sink part in a Continuous crawl before rolling to a new complete, independently readable part: 1 GiB (1073741824) by default (ADR 0139). A per-Sink `sinks.<name>.files.part.max_bytes` overrides this. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::CountFromOne,
    default: default_sink_files_rotate_size,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `sink.files.rotate_after` (ADR 0139, issue 1864).
pub const SINK_FILES_ROTATE_AFTER: Setting = Setting {
    name: "sink.files.rotate_after",
    description: "Maximum age in milliseconds of an open Files-mode Sink part in a Continuous crawl before rolling to a new complete, independently readable part: 24 hours (86400000) by default (ADR 0139). A per-Sink `sinks.<name>.files.part.max_age` overrides this. Accepted on a batch crawl, where `config explain` marks it inactive.",
    kind: ValueKind::Duration,
    default: default_sink_files_rotate_after,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `sink.reprobe_interval` yields to `crawl.continuous = false`.
pub const SINK_REPROBE_INTERVAL_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &SINK_REPROBE_INTERVAL,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl probes its Sinks only at its start",
};

/// `sink.files.rotate_size` yields to `crawl.continuous = false`.
pub const SINK_FILES_ROTATE_SIZE_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &SINK_FILES_ROTATE_SIZE,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl uses per-Sink Files part bounds",
};

/// `sink.files.rotate_after` yields to `crawl.continuous = false`.
pub const SINK_FILES_ROTATE_AFTER_YIELDS_TO_BATCH: Yielding = Yielding {
    key: &SINK_FILES_ROTATE_AFTER,
    when: any_value,
    to: &CRAWL_CONTINUOUS,
    to_values: is_false,
    unless: None,
    reason: "a batch crawl uses per-Sink Files part bounds",
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[WEBSUB_LISTENER_REQUIRED],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        CRAWL_CONTINUOUS,
        CRAWL_CONTINUOUS_PRESET,
        CRAWL_CONTINUOUS_MAX_ENTRY_AGE,
        CRAWL_CONTINUOUS_RETENTION,
        CRAWL_CONTINUOUS_MERGED_KEPT,
        CRAWL_CONTINUOUS_FORGET_AFTER,
        CRAWL_SITEMAP_READ_LASTMOD,
        CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS,
        CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION,
        CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW,
        CRAWL_SITEMAP_NEWS_REVISIT,
        CRAWL_SITEMAP_REVISIT,
        CRAWL_SYNDICATION_REVISIT,
        CRAWL_SYNDICATION_DISCOVER,
        CRAWL_SYNDICATION_WEBSUB_MODE,
        CRAWL_SYNDICATION_WEBSUB_POLL_FACTOR,
        REVISIT_POLICY,
        REVISIT_CHANGE_CHECK,
        REVISIT_ON_UNCHANGED,
        REVISIT_ON_ERROR,
        REVISIT_GONE_AFTER,
        REVISIT_SITE_HINTS_CACHE_CONTROL,
        REVISIT_SITE_HINTS_EXPIRES,
        REVISIT_SITE_HINTS_RETRY_AFTER,
        REVISIT_SITE_HINTS_CHANGEFREQ,
        REVISIT_SITE_HINTS_PRIORITY,
        REVISIT_SITE_HINTS_LASTMOD,
        REVISIT_SITE_HINTS_TTL,
        REVISIT_SITE_HINTS_SY_UPDATE_PERIOD,
        CRAWL_REVISIT_ORDER,
        CRAWL_REVISIT_DOMAIN_SHARE,
        SINK_REPROBE_INTERVAL,
        SINK_FILES_ROTATE_SIZE,
        SINK_FILES_ROTATE_AFTER,
    ],
    hook_stages: &[],
    shared_type_values: &[],
};
