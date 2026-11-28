//! What a crawl's Run report adds to every Run's (ADR 0102): how its
//! requests ended, its Records per Dataset, its Sinks, its Frontier's
//! learned URL rules and its sitemaps; the warnings Foxhound adds to the
//! warning table, such as `trap_links_off`, `learning_off` and the
//! warnings of a per-page feature switched off (ADR 0138); and the
//! Completeness reasons a crawl adds to every Run's (ADRs 0005, 0045,
//! 0048, 0107, 0118 and 0120), each named by its setting or its cause.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind,
    ProtocolVersion, Reach, SharedType, SharedTypeValue, Stability, schema_of,
};
use crate::clean_up_rules::CleanUpRulesReport;
use crate::milliseconds::Milliseconds;
use crate::point_in_time::PointInTime;
use crate::run::completeness::reason;
use crate::run::{
    Checkpoint, EndingError, Lifecycle, NothingDone, PlanReport, PluginRun, RecordingReport, RunId,
    RunParams, RunReport, RunUsage, RunWarning, StopReason, UncertainEffect,
};
use crate::settings::{ExplainedSetting, WeakenedSetting};

use super::crawl::RESPONSE_UNAVAILABLE;
use super::frontier::{
    CRAWL_MAX_DEPTH, CRAWL_MAX_PATH_SEGMENTS, CRAWL_MAX_REQUESTS, CRAWL_MAX_SEGMENT_REPEATS,
    CRAWL_MAX_SITEMAP_NESTING, CRAWL_MAX_URL_LENGTH, CRAWL_PATH_BUDGETS,
};
use super::outcomes::DatasetRecords;
use super::sink::GuaranteeClass;
pub use super::sink::SinkStatus;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// The warning that a crawl ran with its trap-link detection off.
pub const TRAP_LINKS_OFF: &str = "trap_links_off";

/// The warning that a crawl ran with `frontier.learning` off, so its
/// Frontier learned no rule (ADR 0138).
pub const LEARNING_OFF: &str = "learning_off";

/// The warning that a crawl ran with `provenance.log` off, so its Run trace
/// holds no Provenance log (ADR 0138).
pub const PROVENANCE_OFF: &str = "provenance_off";

/// The warning that a crawl ran with `dataset.records` off, so it kept no
/// Record (ADR 0138).
pub const RECORDS_OFF: &str = "records_off";

/// The warning that a crawl ran with `fetch.block_classification` off, so
/// no document was read for a Block cause (ADR 0138).
pub const BLOCK_CLASSIFICATION_OFF: &str = "block_classification_off";

/// The warning that a Session replacing one a block retired found every
/// block of the Run's local addresses blocked on its domain, so it rotated
/// within one (ADR 0044).
pub const LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK: &str = "local_address_rotated_within_block";
/// The warning that the installed browser's version could not be read, so
/// a `standard` Session's own HTTP transport presented no browser identity
/// (ADR 0021).
pub const BROWSER_VERSION_UNREAD: &str = "browser_version_unread";

/// The warning that a Continuous crawl revisited a URL last served by a
/// browser tier using `signature` instead of the configured
/// `revisit.change_check` (ADR 0139).
pub const REVISIT_BROWSER_SIGNATURE: &str = "revisit_browser_signature";

/// The warning that a domain in a Continuous crawl fell behind its revisit
/// schedule because Politeness limits hold its requests (ADR 0086, ADR 0139).
pub const REVISIT_DOMAIN_BEHIND: &str = "revisit_domain_behind";

/// The warning that a Continuous crawl has no Sink configured, so committed
/// Records remain in its run file and the file will keep growing (ADR 0139).
pub const CONTINUOUS_NO_SINK: &str = "continuous_no_sink";

/// The warning that a sitemap file of at least 10 entries carried the same
/// `<lastmod>` on at least 90 % of its entries, so its dates were ignored as
/// generated at build time (ADR 0139, spec #1836).
pub const LASTMOD_GENERATED: &str = "lastmod_generated";

/// The warning that `crawl.syndication.websub.mode: auto` started without a
/// configured `http_listener.public_url`, so `WebSub` subscriptions were
/// disabled and the crawl polls feeds normally (ADR 0139, issue 1880).
pub const WEBSUB_LISTENER_UNAVAILABLE: &str = "websub_listener_unavailable";

/// The warning that a syndication feed advertised a `WebSub` hub on a private
/// address, which was refused (ADR 0139, issue 1880).
pub const WEBSUB_PRIVATE_HUB: &str = "websub_private_hub";

/// The warning that a `WebSub` delivery arrived with an invalid
/// `X-Hub-Signature` and was ignored (ADR 0139, issue 1880).
pub const WEBSUB_BAD_SIGNATURE: &str = "websub_bad_signature";

/// The warning that a verified `WebSub` lease expired before renewal was
/// verified, restoring normal syndication polling (ADR 0139, issue 1880).
pub const WEBSUB_LEASE_LAPSED: &str = "websub_lease_lapsed";

/// The Completeness reason of the URLs learned traps refused (ADR 0005).
pub const TRAP_PATH: &str = "trap_path";
/// The Completeness reason of listings paged only by an offset (ADR 0005).
pub const OFFSET_PAGINATION: &str = "offset_pagination";
/// The Completeness reason of the offset URLs learned cursors refused
/// (ADR 0005).
pub const CURSOR_PAGINATION: &str = "cursor_pagination";
/// The Completeness reason of the URLs a learned rule merged before a
/// contradicting pair stopped it, which the crawl did not get back (ADR
/// 0005).
pub const LEARNED_RULE_STOPPED: &str = "learned_rule_stopped";
/// The Completeness reason of the requests the Model allowance skipped
/// (ADR 0107).
pub const MODEL_ALLOWANCE: &str = "model_allowance";
/// The Completeness reason of the requests that ended `failed` with an
/// Error code other than `response_unavailable`, which has its own (ADRs
/// 0005 and 0102).
pub const FAILED_REQUESTS: &str = "failed_requests";
/// The Completeness reason of the pages left `blocked` with
/// `payment_required` (ADR 0045).
pub const PAYMENT_REQUIRED: &str = "payment_required";
/// The Completeness reason of the pages left `blocked` with
/// `consent_required` (ADR 0048).
pub const CONSENT_REQUIRED: &str = "consent_required";

/// A crawl's Run report (ADR 0102): what a crawl adds to every Run's
/// report, a part no area supplied being absent. On the wire, a crawl's
/// parts sit beside every Run's, which a reader of [`RunReport`] keeps among
/// its `kind_parts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlRunReport {
    /// How its requests ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub requests: Option<RequestCounts>,
    /// Its Records, per Dataset (ADR 0103).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records: Option<Vec<DatasetRecords>>,
    /// Each Sink that applies to it (ADRs 0026 and 0103).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sinks: Option<Vec<SinkReport>>,
    /// Its Frontier's learned URL rules (ADR 0005).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub learned_rules: Option<Vec<LearnedRule>>,
    /// Each sitemap seed's sitemaps, as its progress gives them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sitemaps: Option<Vec<SitemapReport>>,
    /// Each syndication source's reads, failures and entry counts (ADR 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sources: Option<Vec<SourceReport>>,
    /// URLs in a Continuous crawl changing faster than their Revisit policy's
    /// `min` interval allows, each clamped to `min` (ADR 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revisits_at_min: Option<Vec<String>>,
    /// Freshness metrics of a Continuous crawl: revisits overdue, lag,
    /// revisit outcome counts and trusted `<lastmod>` hosts, overall and
    /// per domain (ADR 0139). Absent on a batch crawl.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub freshness: Option<FreshnessReport>,
    /// What every Run's report holds.
    #[serde(flatten)]
    pub report: RunReport,
}

/// Freshness metrics of a Continuous crawl (ADR 0139): revisits overdue,
/// median and largest lag across overdue revisits, counts of `unchanged`,
/// `gone` and changed revisits, and trusted `<lastmod>` hosts, overall
/// and per domain.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FreshnessReport {
    /// How many scheduled revisits are currently overdue.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub overdue: u64,
    /// Median lag across overdue revisits; absent when none are overdue.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::milliseconds::nullable"
    )]
    #[schemars(with = "Option<Milliseconds>", extend("arrived_in" = "0.1"))]
    pub median_lag: Option<Duration>,
    /// Largest lag across overdue revisits; absent when none are overdue.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::milliseconds::nullable"
    )]
    #[schemars(with = "Option<Milliseconds>", extend("arrived_in" = "0.1"))]
    pub largest_lag: Option<Duration>,
    /// How many revisits ended `unchanged`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unchanged: u64,
    /// How many URLs ended `gone`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub gone: u64,
    /// How many revisits observed a change (excluding first visits).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub changed: u64,
    /// Hosts whose sitemap `<lastmod>` claims are currently trusted, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub trusted_lastmod_hosts: Vec<String>,
    /// Per-host `<lastmod>` trust ledger entries (confirmed, false claims,
    /// misses, and current trust status), sorted by host (ADR 0139, spec #1836).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lastmod_trust: Vec<LastmodTrustHost>,
    /// False claims per host from unlearned freshness hints
    /// (`news:publication_date` and feed update dates, ADR 0139, spec #1836).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub news_false_claims: BTreeMap<String, u64>,
    /// The same Freshness metrics broken down per domain, sorted by domain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub domains: Vec<DomainFreshness>,
}

/// Per-host `<lastmod>` trust counts in a Continuous crawl's Freshness report
/// (ADR 0139, spec #1836).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LastmodTrustHost {
    /// Host name whose `<lastmod>` claims were judged.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub host: String,
    /// Whether this host's `<lastmod>` claims are currently trusted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub trusted: bool,
    /// Total `<lastmod>` claims judged for this host.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub claims_judged: u64,
    /// Claims confirmed by a content change on the next revisit.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub confirmed: u64,
    /// Claims disproved by an unchanged revisit.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub false_claims: u64,
    /// Content changes observed on revisits with no open `<lastmod>` claim
    /// (counted and reported, never counted against trust).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub misses: u64,
}

/// Freshness metrics for one domain in a Continuous crawl (ADR 0139).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DomainFreshness {
    /// The domain key.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub domain: String,
    /// How many scheduled revisits on this domain are currently overdue.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub overdue: u64,
    /// Median lag across overdue revisits on this domain; absent when none are overdue.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::milliseconds::nullable"
    )]
    #[schemars(with = "Option<Milliseconds>", extend("arrived_in" = "0.1"))]
    pub median_lag: Option<Duration>,
    /// Largest lag across overdue revisits on this domain; absent when none are overdue.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::milliseconds::nullable"
    )]
    #[schemars(with = "Option<Milliseconds>", extend("arrived_in" = "0.1"))]
    pub largest_lag: Option<Duration>,
    /// How many revisits on this domain ended `unchanged`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unchanged: u64,
    /// How many URLs on this domain ended `gone`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub gone: u64,
    /// How many revisits on this domain observed a change (excluding first visits).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub changed: u64,
    /// Hosts in this domain whose sitemap `<lastmod>` claims are currently trusted, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub trusted_lastmod_hosts: Vec<String>,
}

// ADR 0139: `RunReportSoFar` carries the same parts as `RunReport` without
// Verdict, Completeness, or `ended_at`, so `RunReport`'s fields stay required.
// jscpd:ignore-start
/// What `run.report_so_far` answers for a Continuous crawl while it runs
/// (ADR 0139): built from the same parts as the Run report, with no Verdict
/// and no Completeness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunReportSoFar {
    /// The Run's ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Where it stands in its lifecycle (`running` while live).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lifecycle: Lifecycle,
    /// Why it stopped, if it already ended stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stop_reason: Option<StopReason>,
    /// When it started.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub started_at: SystemTime,
    /// What it has used so far, as the Usage ledger charged it, with the
    /// Limits that apply to it (ADR 0101).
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
    /// Each effective value it runs with, when recorded (ADR 0028).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Option<Vec<ExplainedSetting>>,
    /// Each Plugin that ran (ADRs 0016 and 0033).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub plugins: Option<Vec<PluginRun>>,
    /// What the areas warn of so far, each with a code and a message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub warnings: Vec<RunWarning>,
    /// What it did with the Response recording its start named (ADR 0105).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording: Option<RecordingReport>,
    /// The Clean-up rules version and publication date the Run holds to, and
    /// any switches adopted under `clean_up.follow_latest` (ADRs 0047 and
    /// 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub clean_up_rules: Option<CleanUpRulesReport>,
    /// The last Checkpoint written of it in this engine, when one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub checkpoint: Option<Checkpoint>,
    /// Why the Run did nothing, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub nothing_done: Option<NothingDone>,
    /// Each Effect left uncertain so far (ADR 0106).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub uncertain_effects: Option<Vec<UncertainEffect>>,
    /// The error that ended it, if it already ended failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub error: Option<EndingError>,
    /// How its requests ended so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub requests: Option<RequestCounts>,
    /// Its Records so far, per Dataset (ADR 0103).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records: Option<Vec<DatasetRecords>>,
    /// Each Sink that applies to it (ADRs 0026 and 0103).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sinks: Option<Vec<SinkReport>>,
    /// Its Frontier's learned URL rules so far (ADR 0005).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub learned_rules: Option<Vec<LearnedRule>>,
    /// Each sitemap seed's sitemaps so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sitemaps: Option<Vec<SitemapReport>>,
    /// Each syndication source's reads, failures and entry counts so far (ADR 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sources: Option<Vec<SourceReport>>,
    /// URLs changing faster than their Revisit policy's `min` interval allows (ADR 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revisits_at_min: Option<Vec<String>>,
    /// Freshness metrics overall and per domain (ADR 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub freshness: Option<FreshnessReport>,
}
// jscpd:ignore-end

impl RunReportSoFar {
    /// Projects a [`CrawlRunReport`] assembled from a Continuous crawl's
    /// state into a [`RunReportSoFar`], dropping Verdict, Completeness and
    /// `ended_at`.
    #[must_use]
    pub fn from_crawl_report(crawl: CrawlRunReport) -> Self {
        let CrawlRunReport {
            requests,
            records,
            sinks,
            learned_rules,
            sitemaps,
            sources,
            revisits_at_min,
            freshness,
            report,
        } = crawl;
        Self {
            run_id: report.run_id,
            lifecycle: report.lifecycle,
            stop_reason: report.stop_reason,
            started_at: report.started_at,
            usage: report.usage,
            weakened: report.weakened,
            plan: report.plan,
            policy_version: report.policy_version,
            settings: report.settings,
            plugins: report.plugins,
            warnings: report.warnings,
            recording: report.recording,
            clean_up_rules: report.clean_up_rules,
            checkpoint: report.checkpoint,
            nothing_done: report.nothing_done,
            uncertain_effects: report.uncertain_effects,
            error: report.error,
            requests,
            records,
            sinks,
            learned_rules,
            sitemaps,
            sources,
            revisits_at_min,
            freshness,
        }
    }
}

/// `run.report_so_far` (ADR 0139).
pub const RUN_REPORT_SO_FAR: Operation = Operation {
    name: "run.report_so_far",
    description: "Reads a Continuous crawl's report while it runs: its Lifecycle, Usage, Learned rules, Sinks, warnings and Freshness, built from the same parts as the Run report, with no Verdict and no Completeness. A Run another engine works is read through that engine, and one no engine works from its committed state, never taking its writer lock. On a Run that is not a Continuous crawl, fails with `run_not_continuous`; on a Run ID the Run index does not list, fails with `run_not_found`.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<RunParams>,
    result: schema_of::<RunReportSoFar>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `run_not_continuous` (ADR 0139).
pub const RUN_NOT_CONTINUOUS: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "run_not_continuous",
    description: "The Run is not a Continuous crawl, so `run.report_so_far` does not apply to it; call `run.report` once it ends. The details name the Run.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// How a crawl's requests ended (ADR 0079).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestCounts {
    /// How many succeeded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub succeeded: u64,
    /// How many failed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failed: u64,
    /// How many were skipped.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub skipped: u64,
    /// How many a site blocked.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub blocked: u64,
    /// How many Continuous crawl revisits ended unchanged (ADR 0139).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unchanged: u64,
    /// How many Continuous crawl URLs ended gone (ADR 0139).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub gone: u64,
    /// How many were left pending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pending: u64,
    /// The skipped ones, by skip reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub by_skip_reason: Vec<CountOf>,
    /// The failed ones, by Error code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub by_error_code: Vec<CountOf>,
    /// The blocked ones, by Block cause.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub by_block_cause: Vec<CountOf>,
}

/// How many requests ended for one reason, code or cause.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CountOf {
    /// The reason, code or cause.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// How many.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub count: u64,
}

/// A Sink that applies to a crawl's Run (ADRs 0026 and 0103).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinkReport {
    /// Its name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// Its Guarantee class.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub guarantee_class: GuaranteeClass,
    /// How many deliveries are dead letters.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dead_letters: u64,
    /// How many deliveries fell outside the destination's deduplication
    /// window, and so were at least once.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outside_dedup_window: u64,
    /// Its delivery status.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: SinkStatus,
    /// For an inactive Sink, the Dataset names it gave that the crawl does
    /// not declare.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub undeclared_datasets: Vec<String>,
}

/// A URL rule the Frontier learned from the pages it fetched (ADRs 0005
/// and 0120), on one host and so never across a registrable domain, with
/// its evidence and every URL it merged, so each merge can be audited.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearnedRule {
    /// What it learned.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: LearnedRuleKind,
    /// The host it holds on.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub host: String,
    /// The path it holds on: a trap's path pattern, its numeric,
    /// date-like and hexadecimal segments written `{number}`, `{date}` and
    /// `{hex}`, or the path of a listing whose cursor replaced its offset;
    /// absent for a rule of the whole host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
    /// The query parameter it is about: one that has no effect, or the
    /// offset parameter a cursor replaced; absent for a trap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub parameter: Option<String>,
    /// The form it merges, for an `equivalent_form`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub form: Option<EquivalentForm>,
    /// What it was learned from, naming the URLs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub evidence: String,
    /// The pair of pages that contradicted it, naming their URLs: both
    /// forms fetched, neither redirected, and their page signatures
    /// differ. From then on it merges nothing more; absent while it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub contradiction: Option<String>,
    /// Each URL it merged with another or refused, in the order the crawl
    /// met them, a pending request it ended `skipped` with `duplicate`
    /// included. In a Continuous crawl, bounded to the last
    /// `crawl.continuous.merged_kept` URLs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub merged: Vec<String>,
    /// Total URLs this rule merged, present on a Continuous crawl where
    /// `crawl.continuous.merged_kept` bounds `merged` (ADR 0139).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub merged_total: Option<u64>,
}

/// What a learned URL rule learned (ADRs 0005 and 0120).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LearnedRuleKind {
    /// A query parameter has no effect on the host's pages: pairs of
    /// URLs differing only by it served pages of matching signatures, so a
    /// URL that differs from an admitted one only by it is a `duplicate`.
    NoEffectParameter,
    /// A path pattern is a trap: its pages brought no new page signature
    /// and no URL outside it, so its URLs are not added, with
    /// `trap_path`.
    TrapPath,
    /// Two forms of the host's URLs serve one page, so a URL in one form
    /// is a `duplicate` of an admitted one in the other.
    EquivalentForm,
    /// A listing pages by a cursor as well as by an offset: its offset
    /// URLs not yet fetched are not added, with `duplicate`, and the cursor
    /// is followed.
    CursorPagination,
}

/// Two spellings of one host's URLs a learned `equivalent_form` merges
/// (ADR 0120), each learned on evidence: a redirect from one to the
/// other, pairs of pages of matching signatures, or pages whose
/// `rel=canonical` differs from their URL only by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EquivalentForm {
    /// One leading `www.` label against the bare host, the rule's host.
    Www,
    /// `http` against `https`.
    Scheme,
    /// A path with a trailing slash against the same path without it.
    TrailingSlash,
    /// A final `index.html` against its folder.
    IndexHtml,
    /// A final `index.php` against its folder.
    IndexPhp,
}

/// How many sitemaps a sitemap seed could not read [`SitemapReport`] lists
/// one by one; the rest are counted.
pub const SITEMAP_FAILURES_LISTED: usize = 20;

/// A sitemap seed's sitemaps (ADR 0102): those it read, those it could
/// not, and its entries added and not added, counted, never listed, since
/// a sitemap holds up to 50,000.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SitemapReport {
    /// The sitemap or robots.txt the seed named.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub seed: String,
    /// How many of its sitemaps were read, nested ones included; a
    /// robots.txt is none.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub read: u64,
    /// How many of its sitemaps could not be read.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failed: u64,
    /// The first 20 of those, by URL, each with why.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failures: Vec<SitemapFailure>,
    /// How many of its sitemaps' entries were added.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub added: u64,
    /// How many of its sitemaps' entries were not.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub not_added: u64,
    /// Those not added, by the reason the Frontier gave, `no_rule` for an
    /// entry no rule of the seed matched, sorted by name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub not_added_by_reason: Vec<CountOf>,
}

/// A sitemap a sitemap seed could not read (ADR 0102; pitfall U19).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SitemapFailure {
    /// Its URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Why, as a name: its fetch's Error code (`response_unavailable`,
    /// `response_not_ok` for a status or a file that is no sitemap the
    /// crawl reads, `response_limit_exceeded`), its skip reason
    /// (`robots_txt`), its Block cause, or the reason the Frontier did not
    /// add a nested sitemap (`domain_policy`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// The status its site answered, when one answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: Option<u16>,
    /// Why, in words.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
}

/// A syndication source's reads, failures and entry counts (ADRs 0102 and
/// 0139): entries are counted rather than listed, since a feed can hold up to
/// 50,000.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourceReport {
    /// The URL of the syndication feed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// How many times the feed was read.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub read: u64,
    /// How many times reading the feed failed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failed: u64,
    /// The latest failure when the feed could not be read, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failure: Option<SourceFailure>,
    /// How many of its entries were added.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub added: u64,
    /// How many of its entries were not added.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub not_added: u64,
    /// Those not added, by the reason the Frontier gave, `no_rule` for an
    /// entry no rule matched, sorted by name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub not_added_by_reason: Vec<CountOf>,
}

/// Why a syndication source could not be read (ADRs 0102 and 0139).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourceFailure {
    /// Its URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Why, as a name: its fetch's Error code (`response_unavailable`,
    /// `response_not_ok` for a status or an unreadable feed,
    /// `response_limit_exceeded`), its skip reason (`robots_txt`), or its
    /// Block cause.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// The HTTP status the site answered, when one answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: Option<u16>,
    /// Why, in words.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
}

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[RUN_REPORT_SO_FAR],
    events: &[],
    handler_requests: &[],
    error_codes: &[RUN_NOT_CONTINUOUS],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: TRAP_LINKS_OFF,
            description: "The crawl ran with its trap-link detection off.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: LEARNING_OFF,
            description: "The crawl ran with `frontier.learning` off: its Frontier learned no URL rule, so `learned_rules` is empty by the setting, not for want of evidence.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: PROVENANCE_OFF,
            description: "The crawl ran with `provenance.log` off: its Run trace holds no Provenance log, while each Record still carries its own Provenance.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: RECORDS_OFF,
            description: "The crawl ran with `dataset.records` off: it kept no Record, so its Datasets are empty by the setting, not for want of pages.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: BLOCK_CLASSIFICATION_OFF,
            description: "The crawl ran with `fetch.block_classification` off: no document was read for a Challenge or a captcha, so a page a site blocked may be among its successes.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK,
            description: "A Session replacing one a block retired found every block of `egress.local_addresses` blocked on its domain, so it took an address within a blocked block; `sessions` names it.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: BROWSER_VERSION_UNREAD,
            description: "The installed browser's version could not be read, so a `standard` Session's own HTTP transport presented no browser identity.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: REVISIT_BROWSER_SIGNATURE,
            description: "A Continuous crawl revisited a URL last served by a browser tier using `signature` instead of the configured `revisit.change_check`.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: REVISIT_DOMAIN_BEHIND,
            description: "A domain in a Continuous crawl fell behind its revisit schedule because Politeness limits hold its requests.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: CONTINUOUS_NO_SINK,
            description: "A Continuous crawl has no Sink configured, so committed Records remain in its run file and the file will keep growing.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: LASTMOD_GENERATED,
            description: "A sitemap file of at least 10 entries carried the same `<lastmod>` on at least 90 % of its entries, so its dates were ignored as generated at build time.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: WEBSUB_LISTENER_UNAVAILABLE,
            description: "`crawl.syndication.websub.mode: auto` started without `http_listener.public_url`, so WebSub subscriptions are disabled and syndication feeds poll normally.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: WEBSUB_PRIVATE_HUB,
            description: "A syndication feed advertised a WebSub hub on a private address, which was refused.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: WEBSUB_BAD_SIGNATURE,
            description: "A WebSub push delivery arrived with an invalid `X-Hub-Signature` and was ignored.",
            arrived_in: ARRIVED_IN,
        },
        SharedTypeValue {
            shared_type: SharedType::RunWarningCode,
            name: WEBSUB_LEASE_LAPSED,
            description: "A verified WebSub lease expired before renewal was verified, restoring normal syndication polling.",
            arrived_in: ARRIVED_IN,
        },
        reason(
            CRAWL_MAX_DEPTH.name,
            "`crawl.max_depth` refused URLs the crawl would otherwise have admitted, counted: `incomplete`.",
        ),
        reason(
            CRAWL_MAX_REQUESTS.name,
            "`crawl.max_requests` refused URLs the crawl would otherwise have admitted, counted: `incomplete`.",
        ),
        reason(
            CRAWL_MAX_SITEMAP_NESTING.name,
            "`crawl.max_sitemap_nesting` refused sitemaps nested deeper under their sitemap seed, counted: `incomplete`.",
        ),
        reason(
            CRAWL_PATH_BUDGETS.name,
            "One entry of `crawl.path_budgets` refused URLs past its count, named with its pattern and counted: `incomplete`.",
        ),
        reason(
            MODEL_ALLOWANCE,
            "The Model allowance skipped requests the crawl would otherwise have handled, counted: `incomplete`.",
        ),
        reason(
            FAILED_REQUESTS,
            "Requests ended `failed` with an Error code other than `response_unavailable`, counted by code: `incomplete`, since neither their pages nor the pages only they link are in the results; `retryFailed()` re-admits them.",
        ),
        reason(
            RESPONSE_UNAVAILABLE.name,
            "Requests failed with `response_unavailable`, a site asking to wait longer than `politeness.retry_after.max`, counted: `incomplete`.",
        ),
        reason(
            CRAWL_MAX_URL_LENGTH.name,
            "`crawl.max_url_length` refused URLs the crawl would otherwise have admitted, counted: `unverified`.",
        ),
        reason(
            CRAWL_MAX_PATH_SEGMENTS.name,
            "`crawl.max_path_segments` refused URLs the crawl would otherwise have admitted, counted: `unverified`.",
        ),
        reason(
            CRAWL_MAX_SEGMENT_REPEATS.name,
            "`crawl.max_segment_repeats` refused URLs the crawl would otherwise have admitted, counted: `unverified`.",
        ),
        reason(
            TRAP_PATH,
            "Learned traps refused URLs the crawl would otherwise have admitted, counted: `unverified`.",
        ),
        reason(
            OFFSET_PAGINATION,
            "Listings were paged only by an offset parameter, counted: `unverified`.",
        ),
        reason(
            CURSOR_PAGINATION,
            "Learned cursors refused offset URLs of listings the crawl pages by their cursor instead, counted: `unverified`.",
        ),
        reason(
            LEARNED_RULE_STOPPED,
            "A learned rule that a contradicting pair stopped had merged URLs the crawl did not get back, counted per rule: `unverified`.",
        ),
        reason(
            PAYMENT_REQUIRED,
            "Pages in the crawl's scope were left `blocked` with `payment_required`, counted: `unverified`.",
        ),
        reason(
            CONSENT_REQUIRED,
            "Pages in the crawl's scope were left `blocked` with `consent_required`, counted: `unverified`.",
        ),
    ],
};
