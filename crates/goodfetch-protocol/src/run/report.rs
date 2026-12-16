//! What a Run states about itself when it ends, its Run report (ADR 0102):
//! the three axes with the reasons it is not `verified` or not `complete`
//! (ADR 0029), its Usage with the Limits that apply to it (ADRs 0041 and
//! 0101), the settings that weakened a safeguard (ADR 0028), the parts
//! each area supplies (the Plan, the Plugins, the Response recording, the
//! uncertain Effects), its warnings, and what a crawl adds, kept as the
//! engine sent it so that a Collie reader keeps a crawl's parts.

use crate::milliseconds::Milliseconds;
use crate::point_in_time::PointInTime;
use std::time::{Duration, SystemTime};

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::clean_up_rules::CleanUpRulesReport;
use crate::model::ModelTokens;
use crate::settings::{ExplainedSetting, SettingLimit, WeakenedSetting};

use super::{Checkpoint, Completeness, Lifecycle, LimitScope, Period, RunId};
use super::{StopReason, Verdict};

/// Declares a flat Run report struct (`RunReport` or `RunReportSoFar`) sharing
/// the common Run report fields while letting `RunReport` keep Verdict,
/// Completeness, and `ended_at` required (ADRs 0102 and 0139).
macro_rules! run_report_struct {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            lifecycle_doc = $lifecycle_doc:literal,
            stop_reason_doc = $stop_reason_doc:literal,
            after_stop_reason {
                $(
                    $(#[$after_stop_meta:meta])*
                    pub $after_stop_field:ident: $after_stop_ty:ty,
                )*
            }
            after_started_at {
                $(
                    $(#[$after_start_meta:meta])*
                    pub $after_start_field:ident: $after_start_ty:ty,
                )*
            }
            usage_doc = $usage_doc:literal,
            settings_doc = $settings_doc:literal,
            warnings_doc = $warnings_doc:literal,
            clean_up_rules_doc = $clean_up_rules_doc:literal,
            after_clean_up_rules {
                $(
                    $(#[$after_cleanup_meta:meta])*
                    pub $after_cleanup_field:ident: $after_cleanup_ty:ty,
                )*
            }
            nothing_done_doc = $nothing_done_doc:literal,
            uncertain_effects_doc = $uncertain_effects_doc:literal,
            error_doc = $error_doc:literal,
            tail {
                $(
                    $(#[$tail_meta:meta])*
                    pub $tail_field:ident: $tail_ty:ty,
                )*
            }
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        pub struct $name {
            /// The Run's ID.
            #[schemars(extend("arrived_in" = "0.1"))]
            pub run_id: RunId,
            #[doc = $lifecycle_doc]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub lifecycle: Lifecycle,
            #[doc = $stop_reason_doc]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub stop_reason: Option<StopReason>,
            $(
                $(#[$after_stop_meta])*
                pub $after_stop_field: $after_stop_ty,
            )*
            /// When it started.
            #[serde(with = "crate::point_in_time")]
            #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
            pub started_at: SystemTime,
            $(
                $(#[$after_start_meta])*
                pub $after_start_field: $after_start_ty,
            )*
            #[doc = $usage_doc]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub usage: RunUsage,
            /// Every setting that weakened a safeguard for it (ADR 0028).
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub weakened: Vec<WeakenedSetting>,
            /// What it did with its Plan file (ADR 0091).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub plan: Option<PlanReport>,
            /// The version of the Operator policy it ran under, when one applied
            /// (ADR 0031).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub policy_version: Option<String>,
            #[doc = $settings_doc]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub settings: Option<Vec<ExplainedSetting>>,
            /// Each Plugin that ran (ADRs 0016 and 0033).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub plugins: Option<Vec<PluginRun>>,
            #[doc = $warnings_doc]
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub warnings: Vec<RunWarning>,
            /// What it did with the Response recording its start named (ADR 0105).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub recording: Option<RecordingReport>,
            #[doc = $clean_up_rules_doc]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub clean_up_rules: Option<CleanUpRulesReport>,
            $(
                $(#[$after_cleanup_meta])*
                pub $after_cleanup_field: $after_cleanup_ty,
            )*
            /// The last Checkpoint written of it in this engine, when one was.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub checkpoint: Option<Checkpoint>,
            #[doc = $nothing_done_doc]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub nothing_done: Option<NothingDone>,
            #[doc = $uncertain_effects_doc]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub uncertain_effects: Option<Vec<UncertainEffect>>,
            #[doc = $error_doc]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub error: Option<EndingError>,
            $(
                $(#[$tail_meta])*
                pub $tail_field: $tail_ty,
            )*
        }
    };
}

pub(crate) use run_report_struct;

run_report_struct! {
    /// What a Run states about itself when it ends (ADR 0102). A part no area
    /// supplied is absent, never zero.
    pub struct RunReport {
        lifecycle_doc = "Where it ended.",
        stop_reason_doc = "Why it stopped, when it did.",
        after_stop_reason {
            /// Whether its own checks prove what it committed.
            #[schemars(extend("arrived_in" = "0.1"))]
            pub verdict: Verdict,
            /// Why it is not `verified`, when it is not.
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub verdict_reasons: Vec<AxisReason>,
            /// Whether its results cover its scope.
            #[schemars(extend("arrived_in" = "0.1"))]
            pub completeness: Completeness,
            /// Why it is not `complete`, when it is not.
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub completeness_reasons: Vec<AxisReason>,
        }
        after_started_at {
            /// When it ended.
            #[serde(with = "crate::point_in_time")]
            #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
            pub ended_at: SystemTime,
        }
        usage_doc = "What it used, as the Usage ledger charged it, with the Limits that\napply to it (ADR 0101).",
        settings_doc = "Each effective value it ran with, the layer that set it and the one\nthat locked it, as `config.explain` gives them (ADR 0028).",
        warnings_doc = "What the areas warn of, each with a code and a message.",
        clean_up_rules_doc = "The Clean-up rules version and publication date the Run held to, and\nany switches adopted under `clean_up.follow_latest` (ADRs 0047 and\n0139).",
        after_clean_up_rules {
            /// Set to `"replay"` when the Run used `cache.mode: "replay"` (ADR 0046);
            /// absent otherwise.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub cache_mode: Option<String>,
        }
        nothing_done_doc = "Why the call that answered it did nothing, when it did nothing.",
        uncertain_effects_doc = "Each Effect it left uncertain, until a person reconciles it (ADR\n0106).",
        error_doc = "The error the call that ends it raises: the one that failed a\n`failed` Run, or a write at its end that failed, such as its Plan\nfile's (ADR 0116).",
        tail {
            /// How much work a resumed Run redid after its prior epoch stopped with
            /// uncommitted Run-state batch writes or in-flight attempts (ADRs 0122
            /// and 0142). Absent when nothing was redone.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[schemars(extend("arrived_in" = "0.1"))]
            pub redone: Option<RedoneReport>,
            /// What its kind adds, such as a crawl's `requests`, `records`,
            /// `sinks`, `learned_rules` and `sitemaps` (Foxhound's
            /// `CrawlRunReport`), kept as the engine sent them.
            #[serde(flatten)]
            pub kind_parts: Map<String, Value>,
        }
    }
}

/// How much work a resumed Run redid after its prior run epoch stopped on a
/// failed write or crash (ADRs 0122 and 0142).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RedoneReport {
    /// In-flight attempts recovered and redone on resume.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attempts: u64,
    /// Uncommitted writes from a rolled-back Run-state batch that had to be
    /// redone on resume (`0` at `full` or after a clean stop).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub batch_writes: u64,
}

impl RedoneReport {
    /// Whether any work was redone.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.attempts == 0 && self.batch_writes == 0
    }
}

impl RunReport {
    /// Gives it the Verdict `needs_review` for `reason`, which it lists
    /// (ADR 0029). A `rejected` Verdict stays: a failed Success check
    /// outranks every other reason, and a reason never raises a Verdict.
    pub fn needs_review(&mut self, reason: AxisReason) {
        if self.verdict == Verdict::Verified {
            self.verdict = Verdict::NeedsReview;
        }
        self.verdict_reasons.push(reason);
    }

    /// Whether it replayed a Response recording (ADR 0105) or used
    /// `cache.mode: "replay"` (ADR 0046), which marks it in its Run index row.
    pub fn replayed(&self) -> bool {
        self.cache_mode.as_deref() == Some("replay")
            || self
                .recording
                .as_ref()
                .is_some_and(|recording| recording.mode == "replay")
    }
}

/// One reason a Run is not `verified` or not `complete` (ADR 0029).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AxisReason {
    /// What it is, such as `stopped` or `failed`; a reason this reader does
    /// not know is kept as it is.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// What it says, for people.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
    /// How many it counts, when it counts some: the URLs a bound refused,
    /// the pages left at a Block cause, or the requests a stop left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub count: Option<u64>,
    /// The AI task it is about, by its `callId`, when it is about one (ADR
    /// 0100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub call_id: Option<String>,
}

/// An Error code a Run's ending raises, with its message and details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EndingError {
    /// The Error code.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// What it says, for people.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
    /// The code's own details.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub details: Map<String, Value>,
}

/// Who set a Limit, which decides whether it allows paying (ADR 0045).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitSetter {
    /// A person, in the Kennel or an interactive CLI prompt.
    Person,
    /// A managed Operator policy.
    ManagedPolicy,
    /// A Client, which only adds a Limit of its own.
    Client,
}

impl LimitSetter {
    /// Every value, in declaration order.
    pub const ALL: [Self; 3] = [Self::Person, Self::ManagedPolicy, Self::Client];

    /// Its name on the wire and in the Usage ledger.
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }
}

/// What a Run used, as the Usage ledger charged it, and the Limits that
/// apply to it (ADRs 0041 and 0101): what `run.usage` answers and the
/// report carries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunUsage {
    /// Its model calls.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub model: ModelUsage,
    /// How long it held a browser.
    #[serde(with = "crate::milliseconds")]
    #[schemars(with = "Milliseconds", extend("arrived_in" = "0.1"))]
    pub browser_time: Duration,
    /// The bytes it sent and received through a proxy.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub proxy_bytes: u64,
    /// The bytes it sent and received through a Proxy provider's proxies,
    /// by proxy kind (ADR 0021), cheapest kind first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub proxy_bytes_by_kind: Vec<ProxyKindBytes>,
    /// The price of those bytes, by currency, at each provider's configured
    /// price (ADR 0101).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub proxy_price: Vec<UsageAmount>,
    /// The requests it sent.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub requests: u64,
    /// The requests answered from the Response cache, counted apart from
    /// `requests` (ADR 0046).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cache_hits: u64,
    /// Its paid solves, by currency (ADR 0035).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub paid_solves: Vec<UsageAmount>,
    /// Its Paid fetches, by currency (ADR 0045).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub paid_fetches: Vec<UsageAmount>,
    /// Its calls into Plugin kinds' implementations, of every form, and the
    /// time they took, by implementation (ADR 0033), in name order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plugins: Vec<PluginUsage>,
    /// Its Plugins' reported raw spend units, by Plugin and unit, with each
    /// unit's price when priced (ADR 0033), in Plugin then unit order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plugin_units: Vec<PluginUnitUsage>,
    /// Its Plugins' opaque `net.connect` and `proxy_tcp` streams, by
    /// destination (`host:port`), in destination order (ADR 0033).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plugin_streams: Vec<PluginStreamUsage>,
    /// What it used of a Usage kind this engine does not name, kept as the
    /// ledger holds it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub other: Vec<KindUsage>,
    /// Each Limit that applies to it, with what is left of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits: Vec<AppliedLimit>,
    /// Its Model allowance, one entry per kind set (ADR 0107): not a Limit,
    /// so apart from `limits`; empty when none is set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub model_allowance: Vec<ModelAllowance>,
    /// Whether it spent, or reserved, money in a currency no Limit holding
    /// it caps (ADR 0041): *uncapped*.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub uncapped: bool,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// One kind of a Run's Model allowance (ADR 0107): the most model Usage
/// of that kind the Run may spend, past which its model calls are refused
/// while it goes on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelAllowance {
    /// Its kind: `price`, `tokens` or `calls`; a kind this reader does not
    /// know is kept as it is.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: String,
    /// The currency of a `price` allowance, an ISO 4217 code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// What it allows: a count, or millionths of the currency.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: u64,
    /// What remains of it, spent and reserved taken off.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub remains: u64,
    /// When a model call was first refused under it; none until then.
    #[serde(
        with = "crate::point_in_time::nullable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub reached_at: Option<SystemTime>,
    /// The setting that set it, its value and its layer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source: SettingLimit,
}

/// The Usage of a Run's model calls (ADR 0101): their counts and price,
/// and the same per Model reference.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelUsage {
    /// Every call's counts and price.
    #[serde(flatten)]
    pub counts: ModelCounts,
    /// The counts and price of each model called, by Model reference.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub by_model: BTreeMap<String, ModelCounts>,
}

/// What model calls used, and its price (ADR 0101).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelCounts {
    /// The calls, retries and Repairs included.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub calls: u64,
    /// The tokens, input and output, what the `model_tokens` Usage kind
    /// counts.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tokens: u64,
    /// The tokens by part.
    #[serde(flatten)]
    pub parts: ModelTokens,
    /// Their price at the price table's list prices, in its currency: an
    /// estimate, never a bill (ADR 0012). `null` when it needs a price or
    /// a rate the table lacks, never a partial sum.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub price: Option<UsageAmount>,
}

/// The bytes a Run sent and received through proxies of one proxy kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProxyKindBytes {
    /// The proxy kind, such as `residential`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: String,
    /// The bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub bytes: u64,
}

/// What a Run's calls into one implementation of a Plugin kind used: its
/// `plugin_calls` and `plugin_time` (ADR 0033).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginUsage {
    /// The implementation's name, as the setting that chose it names it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plugin: String,
    /// The calls made into it, failed ones included.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub calls: u64,
    /// The time those calls took, in milliseconds.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub time: u64,
}

/// What a Run used of one spend unit a Plugin reported, and its price when
/// priced (ADR 0033).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginUnitUsage {
    /// The Plugin's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plugin: String,
    /// The spend unit's name, as declared in the manifest's `spend` table.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unit: String,
    /// The raw quantity reported, recorded in full.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub quantity: u64,
    /// The price of those units, when priced, in millionths of its currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub price: Option<UsageAmount>,
    /// Marks that this figure came from a Plugin rather than engine
    /// measurement (ADRs 0016 and 0033).
    #[serde(default = "default_true")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub from_plugin: bool,
}

fn default_true() -> bool {
    true
}

/// Opaque stream traffic a Run's Plugins exchanged with one destination
/// (`host:port`) over `net.connect` or `proxy_tcp` (ADR 0033, issue 833).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginStreamUsage {
    /// The destination, formatted as `host:port`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub destination: String,
    /// The bytes sent and received over streams to this destination.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub bytes: u64,
    /// The total time streams to this destination stayed open, in milliseconds.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub time: u64,
}

/// An amount of a Usage kind counted in a currency, or as a count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UsageAmount {
    /// The currency, an ISO 4217 code; none for a count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// A count, or millionths of the currency.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: u64,
}

/// What a Run used of one Usage kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KindUsage {
    /// The Usage kind, a value of a type both Products share.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage_kind: String,
    /// The currency, an ISO 4217 code; none for a count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// A count, or millionths of the currency.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: u64,
}

/// A Limit that applies to a Run (ADRs 0041 and 0101): its scope's kind and
/// ID, what it caps, its period, what it allows, what is left of it and who
/// set it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppliedLimit {
    /// What it is on; a scope kind this reader does not know is kept.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub scope: LimitScope,
    /// The Usage kind it caps.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage_kind: String,
    /// The currency it caps a price in, for a price Limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// Its period; none for a Limit that never starts again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub period: Option<Period>,
    /// When its period starts again; none for a Limit without one.
    #[serde(
        with = "crate::point_in_time::nullable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub resets_at: Option<SystemTime>,
    /// What it allows per period: a count, or millionths of the currency.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: u64,
    /// What is left of it in the current period.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub left: u64,
    /// Who set it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub set_by: LimitSetter,
}

/// What a Run did with its Plan file (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanReport {
    /// The Plan file's path, or none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub file: Option<String>,
    /// The version it used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub version: Option<u64>,
    /// What became of its new versions.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: PlanStatus,
    /// The steps that changed, each Agent task one entry (ADR 0100).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub steps_changed: Vec<String>,
}

/// What became of a Run's new Plan versions (ADR 0091).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    /// Nothing changed.
    Unchanged,
    /// They were written to the Plan file.
    Promoted,
    /// They wait for a person.
    PendingReview,
    /// The Plan file is frozen.
    Frozen,
}

/// Where a Plugin comes from, which sets whether it loads by default (ADRs
/// 0033 and 0035).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Shipped in the engine's own release: allowed by default.
    FirstParty,
    /// Anyone else's: loads only when the Operator policy allows it.
    #[default]
    ThirdParty,
    /// A Private component, which is never first-party: loads only when the
    /// Operator policy allows it.
    Private,
}

impl Origin {
    /// Its name on the wire and in run state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FirstParty => "first_party",
            Self::ThirdParty => "third_party",
            Self::Private => "private",
        }
    }

    /// Reads a stored origin name from run state, returning `None` for an
    /// unrecognised value.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "first_party" => Some(Self::FirstParty),
            "third_party" => Some(Self::ThirdParty),
            "private" => Some(Self::Private),
            _ => None,
        }
    }
}

/// The form an implementation of a Plugin kind ran in (ADRs 0033 and 0104).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginForm {
    /// A confined process Plugin speaking the plugin protocol over stdio.
    #[default]
    Process,
    /// An SDK handler running in the Client's process over JSON-RPC.
    SdkHandler,
    /// An in-process Rust trait implementation in an embedded engine.
    RustTrait,
    /// A Script Hook running in the engine's Script sandbox.
    ScriptHook,
    /// A Bridge Sink running an Airbyte destination or Singer target image in
    /// a rootless container (ADRs 0026 and 0033).
    BridgeSink,
}

impl PluginForm {
    /// Its name on the wire and in run state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::SdkHandler => "sdk_handler",
            Self::RustTrait => "rust_trait",
            Self::ScriptHook => "script_hook",
            Self::BridgeSink => "bridge_sink",
        }
    }

    /// Reads a stored form name from run state, defaulting to `Process` for an
    /// unrecognised value.
    #[must_use]
    pub fn from_stored(value: &str) -> Self {
        match value {
            "sdk_handler" => Self::SdkHandler,
            "rust_trait" => Self::RustTrait,
            "script_hook" => Self::ScriptHook,
            "bridge_sink" => Self::BridgeSink,
            _ => Self::Process,
        }
    }
}

/// How a Plugin that ran in a Run was confined (ADRs 0016 and 0033).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginConfinement {
    /// Full OS confinement for the Plugin's declared network level.
    #[default]
    Full,
    /// Reduced OS confinement for a first-party Plugin, allowed by Operator
    /// policy (`plugins.<name>.reduced_confinement`): `confinement_missing`
    /// names the parts the host could not give.
    Reduced,
    /// Not confined by the engine: the user's own code (an SDK handler or Rust
    /// trait implementation).
    Unconfined,
    /// Confined by the engine's Script sandbox (a Script Hook).
    ScriptSandbox,
    /// Confined by a rootless container runtime (a Bridge Sink).
    Container,
}

impl PluginConfinement {
    /// Its name on the wire and in run state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Reduced => "reduced",
            Self::Unconfined => "unconfined",
            Self::ScriptSandbox => "script_sandbox",
            Self::Container => "container",
        }
    }

    /// Reads a stored confinement state from run state, defaulting to `Full`
    /// for an unrecognised value.
    #[must_use]
    pub fn from_stored(value: &str) -> Self {
        match value {
            "reduced" => Self::Reduced,
            "unconfined" => Self::Unconfined,
            "script_sandbox" => Self::ScriptSandbox,
            "container" => Self::Container,
            _ => Self::Full,
        }
    }
}

/// A Plugin or SDK handler that ran in a Run (ADRs 0016, 0033 and 0104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginRun {
    /// Its name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The form it ran in (`process`, `sdk_handler`, `rust_trait` or
    /// `script_hook`).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub form: PluginForm,
    /// The Plugin kind for an SDK handler (`extract`, `notification`, `secret`,
    /// etc.), so resuming a Run checks registration under the recorded kind;
    /// absent for process Plugins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: Option<String>,
    /// Where a process Plugin came from (`first_party`, `third_party` or
    /// `private`); absent for the user's own code (`sdk_handler`,
    /// `rust_trait`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub origin: Option<Origin>,
    /// The Plugin's digest (`sha256:<hex>`), when it ran from an installed
    /// bundle; absent for SDK handlers and Rust traits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub digest: Option<String>,
    /// The network level it ran at (`none`, `proxy_tcp`, `direct`, or
    /// `unconfined` for an SDK handler or Rust trait).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub network_level: String,
    /// How it was confined (`full`, `reduced`, `script_sandbox` or
    /// `unconfined`).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub confinement: PluginConfinement,
    /// The parts of its confinement the host could not give, under a
    /// reduced confinement the Operator policy allowed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub confinement_missing: Vec<String>,
}

/// What a Run warns of (ADR 0102): a code of the warning table, or of a
/// newer engine's, kept as it is, with its message and what it concerns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunWarning {
    /// Its code.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// What it says, for people.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
    /// The Sessions it concerns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sessions: Vec<String>,
    /// The folder it concerns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub folder: Option<String>,
    /// The file path it concerns, such as a Saved file whose publication failed (ADR 0116).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
    /// Structured details of the warning, such as a file write failure's `reason`,
    /// `os_code`, `side`, `replaced`, and `durability` (ADR 0116).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub details: Option<Map<String, Value>>,
}

/// What a Run did with the Response recording its start named (ADR 0105).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordingReport {
    /// Its mode, such as `record` or `replay`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mode: String,
    /// Its file.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub file: String,
    /// How many recorded responses it used.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub responses_used: u64,
    /// When the oldest of them was fetched.
    #[serde(
        with = "crate::point_in_time::nullable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub recorded_from: Option<SystemTime>,
    /// When the newest of them was fetched.
    #[serde(
        with = "crate::point_in_time::nullable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub recorded_to: Option<SystemTime>,
    /// The engine that wrote them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub written_by: Option<String>,
    /// Each request the recording missed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub misses: Vec<String>,
}

/// Why a call that ends a Run did nothing (ADR 0102's G1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum NothingDone {
    /// The start found the Run ended.
    AlreadyEnded {
        /// When it ended.
        #[serde(with = "crate::point_in_time")]
        #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
        ended_at: SystemTime,
    },
    /// No seed reached a handler: each was refused when added or ended
    /// before its handler ran, counted by why.
    NoSeedHandled {
        /// How many seeds each reason kept from a handler: the reason an
        /// enqueue answered, or how the request ended, by its skip reason,
        /// Error code or Block cause, in the order of the reasons.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(extend("arrived_in" = "0.1"))]
        seeds: Vec<SeedsKept>,
    },
    /// A resume or a retry found nothing left.
    NothingPending,
}

/// How many seeds one reason kept from a handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SeedsKept {
    /// The reason: an enqueue's not-added reason, a skip reason, an Error
    /// code or a Block cause.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
    /// How many seeds it kept.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub count: u64,
}

/// A crawl request named by an uncertain Effect (ADR 0106).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlRequestRef {
    /// The crawl request's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: String,
    /// The crawl request's URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The crawl request's Label.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: String,
}

/// An Effect a Run left uncertain (ADR 0106), until a person reconciles it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UncertainEffect {
    /// Its Effect journal entry.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entry: String,
    /// Its key, for a declared Effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: Option<String>,
    /// Its instruction, for an AI action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub instruction: Option<String>,
    /// The crawl request it ran for, in a crawl; `null` on a Collie Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub request: Option<CrawlRequestRef>,
    /// Why it is uncertain.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
    /// The first command sent for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub first_command: Option<String>,
    /// Since when it is uncertain.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub since: SystemTime,
}
