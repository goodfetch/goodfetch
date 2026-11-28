//! The keys of Foxhound's areas whose own modules do not exist yet, each with
//! its area first (ADR 0083): Paid fetches' (ADR 0045), which a Recipe or a
//! run only narrows or never sets, the delivery's honesty guarantees, which
//! stay locked whatever the layer (ADR 0028), and a crawl's per-domain
//! Politeness (ADRs 0053 and 0086), shared by every run of the user. Each
//! later area moves its keys into its own module.

use serde_json::{Value, json};

use crate::catalog::{
    Authority, Entries, ProtocolVersion, Setting, SharedType, SharedTypeValue, ValueKind,
    WeakeningDirection,
};
use crate::foxhound::fetch::FETCH_HTTP_FROM;
use crate::foxhound::frontier::CRAWL_TRAP_LINKS_AVOID;
pub use crate::politeness::POLITENESS_WEAKENED;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

fn null() -> Value {
    Value::Null
}

fn empty_list() -> Value {
    json!([])
}

fn empty_table() -> Value {
    json!({})
}

fn yes() -> Value {
    Value::Bool(true)
}

fn two_seconds() -> Value {
    json!(2_000)
}

fn a_minute() -> Value {
    json!(60_000)
}

fn fifteen_minutes() -> Value {
    json!(900_000)
}

fn thirty_seconds() -> Value {
    json!(30_000)
}

/// A value below `default` milliseconds, which waits less than the built-in
/// default and so presses a site harder (ADR 0086).
fn shorter_than(value: &Value, default: u64) -> bool {
    value
        .as_u64()
        .is_some_and(|milliseconds| milliseconds < default)
}

fn switched_off(value: &Value) -> bool {
    value == &Value::Bool(false)
}

fn initial_shortened(value: &Value) -> bool {
    shorter_than(value, 2_000)
}

fn max_shortened(value: &Value) -> bool {
    shorter_than(value, 60_000)
}

/// More than one request in flight on a domain key (or `null` for unlimited),
/// ADR 0086's built-in limit.
fn more_than_one(value: &Value) -> bool {
    value.is_null() || value.as_u64().is_some_and(|concurrency| concurrency > 1)
}

/// Less than a second between two starts on a domain key (or `null` for none),
/// ADR 0086's built-in delay.
fn under_a_second(value: &Value) -> bool {
    value.is_null() || shorter_than(value, 1_000)
}

/// A Politeness or Site-preferences key whose pressing-harder values
/// Foxhound's composition records as [`POLITENESS_WEAKENED`], with the
/// built-in default ADR 0086 measures them against.
#[derive(Clone, Copy)]
pub struct PressingHarder {
    /// The key.
    pub setting: &'static Setting,
    /// ADR 0086's built-in default: the catalog's, but for the per-domain
    /// concurrency and delay, which hold none until the fetch tiers set 1
    /// and 1 s.
    pub built_in: fn() -> Value,
}

fn one_second() -> Value {
    json!(1_000)
}

/// The Politeness and Site-preferences keys whose pressing-harder values
/// Foxhound's composition records as [`POLITENESS_WEAKENED`] (ADR 0086);
/// `politeness.sharing` is registered by the engine for both Products.
pub const PRESSING_HARDER: [PressingHarder; 7] = [
    PressingHarder {
        setting: &POLITENESS_DOMAIN_CONCURRENCY,
        built_in: one,
    },
    PressingHarder {
        setting: &POLITENESS_DOMAIN_DELAY,
        built_in: one_second,
    },
    PressingHarder {
        setting: &POLITENESS_BACKOFF_ENABLED,
        built_in: POLITENESS_BACKOFF_ENABLED.default,
    },
    PressingHarder {
        setting: &POLITENESS_BACKOFF_INITIAL,
        built_in: POLITENESS_BACKOFF_INITIAL.default,
    },
    PressingHarder {
        setting: &POLITENESS_BACKOFF_MAX,
        built_in: POLITENESS_BACKOFF_MAX.default,
    },
    PressingHarder {
        setting: &SITE_PREFERENCES_RESPECT_ROBOTS_TXT,
        built_in: SITE_PREFERENCES_RESPECT_ROBOTS_TXT.default,
    },
    PressingHarder {
        setting: &SITE_PREFERENCES_ROBOTS_TXT_USER_AGENT,
        built_in: SITE_PREFERENCES_ROBOTS_TXT_USER_AGENT.default,
    },
];

/// `paid_fetch.domains` (ADR 0045).
pub const PAID_FETCH_DOMAINS: Setting = Setting {
    name: "paid_fetch.domains",
    description: "The registrable domains a run may pay for a page; `*` only when written. Widened only in an Operator policy, user or project configuration, or by a person's answer; a Recipe or a run only narrows it.",
    kind: ValueKind::List(&ValueKind::Text),
    default: empty_list,
    clearable: false,
    authority: Authority::Narrowed,
    weakens: None,
    fixed_for_run: false,
    unbuilt: Some("paid_fetch"),
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `paid_fetch.max_price_per_page` (ADR 0045).
pub const PAID_FETCH_MAX_PRICE_PER_PAGE: Setting = Setting {
    name: "paid_fetch.max_price_per_page",
    description: "The most a run pays for one page, as an amount and its currency such as `0.05 USD`; none by default. Raised only in configuration; a Recipe or a run only lowers it.",
    kind: ValueKind::Price,
    default: null,
    clearable: true,
    authority: Authority::Narrowed,
    weakens: None,
    fixed_for_run: false,
    unbuilt: Some("paid_fetch"),
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `paid_fetch.exchange_rates` (ADR 0045).
pub const PAID_FETCH_EXCHANGE_RATES: Setting = Setting {
    name: "paid_fetch.exchange_rates",
    description: "The fixed rates that convert a price into a Limit's currency, by currency pair. Set only in an Operator policy and user and project configuration.",
    kind: ValueKind::Map(&ValueKind::Text),
    default: empty_table,
    clearable: false,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: Some("paid_fetch"),
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `paid_fetch.chain_rpc_endpoints` (ADR 0045).
pub const PAID_FETCH_CHAIN_RPC_ENDPOINTS: Setting = Setting {
    name: "paid_fetch.chain_rpc_endpoints",
    description: "The RPC endpoint of each chain whose finalized state proves a payment did not settle, by chain. Set only in an Operator policy and user and project configuration.",
    kind: ValueKind::Map(&ValueKind::Text),
    default: empty_table,
    clearable: false,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: Some("paid_fetch"),
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `delivery.write_ids_and_epochs` (ADR 0028).
pub const DELIVERY_WRITE_IDS_AND_EPOCHS: Setting = Setting {
    name: "delivery.write_ids_and_epochs",
    description: "Every write a Sink makes carries its delivery ID and run epoch, an honesty guarantee that stays locked whatever the layer.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Fixed,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `delivery.report_guarantee_class` (ADR 0028).
pub const DELIVERY_REPORT_GUARANTEE_CLASS: Setting = Setting {
    name: "delivery.report_guarantee_class",
    description: "Every delivery reports its Guarantee class, an honesty guarantee that stays locked whatever the layer.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Fixed,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.domain.concurrency` (ADRs 0053 and 0086).
pub const POLITENESS_DOMAIN_CONCURRENCY: Setting = Setting {
    name: "politeness.domain.concurrency",
    description: "How many requests may be in flight at once on one domain key, counted across every run of the user that shares Politeness: a run admits one only while that combined count is below its own value. 1 by default (ADR 0086). A value above 1 (or `null`) is listed in the run's result as one that presses a site harder; a Client acting for a model never sets a value harder than 1 and the layers below.",
    kind: ValueKind::Count,
    default: one,
    clearable: true,
    authority: Authority::NotWeakenedByModel(WeakeningDirection::Higher),
    weakens: Some(more_than_one),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.domain.delay` (ADRs 0053 and 0086).
pub const POLITENESS_DOMAIN_DELAY: Setting = Setting {
    name: "politeness.domain.delay",
    description: "How long a run waits after the last request start on a domain key, by any run of the user that shares Politeness, before it starts another there. 1 s by default (ADR 0086); 0 means no delay. A value below 1 s (or `null`) is listed in the run's result as one that presses a site harder; a Client acting for a model never sets a value shorter than 1 s (or `null`) and shorter than the layers below.",
    kind: ValueKind::Duration,
    default: one_second,
    clearable: true,
    authority: Authority::NotWeakenedByModel(WeakeningDirection::Lower),
    weakens: Some(under_a_second),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.ip.concurrency` (ADRs 0053 and 0086).
pub const POLITENESS_IP_CONCURRENCY: Setting = Setting {
    name: "politeness.ip.concurrency",
    description: "How many crawl requests may be in flight at once to one resolved IP address, counted across every run of the user that shares Politeness: a run admits one only while that combined count is below its own value. At least 1; none by default, for no per-IP cap.",
    kind: ValueKind::Count,
    default: null,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: Some("politeness_ip_concurrency"),
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn no() -> Value {
    Value::Bool(false)
}

fn one() -> Value {
    json!(1)
}

/// `politeness.domain.adaptive_delay` (spec #582's Settings; ADR 0086).
pub const POLITENESS_DOMAIN_ADAPTIVE_DELAY: Setting = Setting {
    name: "politeness.domain.adaptive_delay",
    description: "Whether a domain key's delay between request starts lengthens as its responses slow: on, the delay is the longer of `politeness.domain.delay` and the exponentially weighted mean (weight 0.3) of the latency of its last responses on the `http` tier, that mean capped at `politeness.backoff.max`. It only lengthens the delay, never below `politeness.domain.delay`. Off by default.",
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

/// `politeness.domain.rate` (spec #582's Settings; ADRs 0053 and 0086).
pub const POLITENESS_DOMAIN_RATE: Setting = Setting {
    name: "politeness.domain.rate",
    description: "How many crawl requests a minute may start on one domain key, counted across every run of the user that shares Politeness, as a token bucket of `politeness.domain.burst` tokens refilled at this rate: 30 holds a site to 30 requests a minute. Each run is held to its own value; the delay between starts still applies. None by default.",
    kind: ValueKind::Count,
    default: null,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.domain.burst` (spec #582's Settings; ADRs 0053 and 0086).
pub const POLITENESS_DOMAIN_BURST: Setting = Setting {
    name: "politeness.domain.burst",
    description: "How many crawl requests may start at once on one domain key under `politeness.domain.rate`, the size of its token bucket: 1 by default, so the starts are spread evenly over the minute. A value of 0 is read as 1.",
    kind: ValueKind::Count,
    default: one,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.backoff.enabled` (ADRs 0021, 0023 and 0086).
pub const POLITENESS_BACKOFF_ENABLED: Setting = Setting {
    name: "politeness.backoff.enabled",
    description: "Whether a domain that answers 429, 502, 503 or 504, or does not answer in time, is backed off, and its `Retry-After` waited out, for every run of the user that shares Politeness. Off, the run ignores both, and it is listed in the run's result; a Client acting for a model never switches it off unless the layers below already do.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::NotWeakenedByModel(WeakeningDirection::Equal),
    weakens: Some(switched_off),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.backoff.initial` (ADRs 0021, 0086 and 0118).
pub const POLITENESS_BACKOFF_INITIAL: Setting = Setting {
    name: "politeness.backoff.initial",
    description: "The shortest wait of a domain's backoff: each wait is drawn at random between it and three times the previous wait (the first between it and three times it), never above `politeness.backoff.max`: 2 s. A shorter value is listed in the run's result; a Client acting for a model never sets a value shorter than 2 s and shorter than the layers below.",
    kind: ValueKind::Duration,
    default: two_seconds,
    clearable: false,
    authority: Authority::NotWeakenedByModel(WeakeningDirection::Lower),
    weakens: Some(initial_shortened),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.backoff.max` (ADRs 0021, 0086 and 0118).
pub const POLITENESS_BACKOFF_MAX: Setting = Setting {
    name: "politeness.backoff.max",
    description: "The longest wait of a domain's backoff: 60 s. A `Retry-After` may hold the domain longer, up to `politeness.retry_after.max`. A shorter value is listed in the run's result; a Client acting for a model never sets a value shorter than 60 s and shorter than the layers below.",
    kind: ValueKind::Duration,
    default: a_minute,
    clearable: false,
    authority: Authority::NotWeakenedByModel(WeakeningDirection::Lower),
    weakens: Some(max_shortened),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `politeness.retry_after.max` (ADR 0118).
pub const POLITENESS_RETRY_AFTER_MAX: Setting = Setting {
    name: "politeness.retry_after.max",
    description: "The longest a crawl waits for the time a site's `Retry-After` asks, past `politeness.backoff.max`: 15 minutes. When the site asks for longer, nothing is sent to its domain before that time and nothing waits for it: the request whose response asked, and each request admitted to the domain meanwhile, ends `failed` with `response_unavailable`, and `run.retry_failed` re-admits them once the site is back. Whatever its value, nothing is sent sooner than the site asked.",
    kind: ValueKind::Duration,
    default: fifteen_minutes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Any value, which names a robots.txt group beside Foxhound's and so may
/// press a site harder (ADR 0086).
fn set(value: &Value) -> bool {
    !value.is_null()
}

/// `site_preferences.robots_txt_user_agent` (ADRs 0086 and 0090).
pub const SITE_PREFERENCES_ROBOTS_TXT_USER_AGENT: Setting = Setting {
    name: "site_preferences.robots_txt_user_agent",
    description: "The operator's own robots.txt product token, letters, `_` and `-`: a crawl obeys the robots.txt groups naming it merged with those naming `goodfetch-foxhound`, each matched as a whole token in any case, and the `*` group only when neither has one. None by default. A value is listed in the run's result as one that presses a site harder; a Client acting for a model never sets it.",
    kind: ValueKind::Text,
    default: null,
    clearable: true,
    authority: Authority::NotByModel,
    weakens: Some(set),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `site_preferences.respect_robots_txt` (ADRs 0016 and 0086).
pub const SITE_PREFERENCES_RESPECT_ROBOTS_TXT: Setting = Setting {
    name: "site_preferences.respect_robots_txt",
    description: "Whether every crawl request, start URLs and sitemap entries included, and every navigation a handler makes, obeys the site's robots.txt (RFC 9309): a request it disallows, or one waiting on a robots.txt that answers 429 or 5xx or no answer, with no earlier copy, until its retries ran out, ends `skipped` with `robots_txt` and its handler never runs. On by default. Off, robots.txt is neither fetched, read nor stored, and no Crawl-delay is recorded from it, unless `site_preferences.mark_robots_txt_ignored` marks the Records taken against it, the AI-use signals read its `Content-Signal` lines, or a sitemap seed names it for its `Sitemap` lines; its rules are then not applied, and it is listed in the run's result as a value that presses a site harder; a Client acting for a model never switches it off unless the layers below already do.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::NotWeakenedByModel(WeakeningDirection::Equal),
    weakens: Some(switched_off),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `site_preferences.mark_robots_txt_ignored` (ADRs 0086 and 0138).
pub const SITE_PREFERENCES_MARK_ROBOTS_TXT_IGNORED: Setting = Setting {
    name: "site_preferences.mark_robots_txt_ignored",
    description: "Whether, while `site_preferences.respect_robots_txt` is off, each Record of a crawl request its origin's robots.txt disallows carries `robots_txt: \"ignored\"` in its Provenance, so that what was taken against a site's stated preferences can be found. Off by default, robots.txt is then not read for it. On, each origin's robots.txt is read once from the copy the user's runs share, and each request costs one match against it.",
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

/// `site_preferences.max_crawl_delay` (ADRs 0016 and 0086).
pub const SITE_PREFERENCES_MAX_CRAWL_DELAY: Setting = Setting {
    name: "site_preferences.max_crawl_delay",
    description: "The longest robots.txt Crawl-delay a crawl waits out between request starts on a domain key while `site_preferences.respect_robots_txt` is on: 30 s. A host asking for more has its crawl requests skipped with `crawl_delay`, and its delay is not raised.",
    kind: ValueKind::Duration,
    default: thirty_seconds,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `provenance.log` (ADRs 0047 and 0138).
pub const PROVENANCE_LOG: Setting = Setting {
    name: "provenance.log",
    description: "Whether the Run writes its Provenance log, `trace/provenance.jsonl` in its Run trace (ADR 0047): an entry for each step of a page or a request that its Records' own Provenance does not hold, such as the tier that fetched it, what the Clean-up rules removed from a page read, a hedge sent or a response shared. On by default. Off, no entry is masked, encoded or written, so the Run trace holds no Provenance log, while each Record still carries its own Provenance; it is recorded in the Audit log, listed in the run's result, and the Run report's warning `provenance_off` says so.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: Some(switched_off),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `dataset.records` (ADRs 0103 and 0138).
pub const DATASET_RECORDS: Setting = Setting {
    name: "dataset.records",
    description: "Whether the crawl keeps Records (ADR 0103): each Record a handler answers or pushes, or a code-free crawl reads from a page, checked against its Dataset's schema and committed with its attempt. On by default. Off, for a crawl that only fetches and follows, no Record is validated, encoded or committed, and a code-free crawl reads no format or field for one; a Record named for a Dataset the crawl does not declare is still refused with `dataset_unknown`. Each succeeded request's outcome says `records_off`, `run.records` reads none, and the Run report's warning `records_off` says why; it is recorded in the Audit log and listed in the run's result.",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: Some(switched_off),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.block_classification` (ADRs 0035 and 0138).
pub const FETCH_BLOCK_CLASSIFICATION: Setting = Setting {
    name: "fetch.block_classification",
    description: "Whether each document a tier short of the browser serves, its request's own or one a handler's navigation reaches, is read by the Block classification rules (ADR 0035) for a Challenge or a captcha, which moves its request to the browser under `fetch.tier: auto` and ends it `blocked` under a forced tier. On by default. Off, no document is read by them, so nothing a page holds moves its request or ends it `blocked`, and a Challenge page is handled as the page it is; a status the Politeness rule reads, such as 429, still backs its domain off. It is recorded in the Audit log, listed in the run's result, and the Run report's warning `block_classification_off` says so; the Run's Verdict is then `needs_review`, with a reason naming this key (ADR 0029).",
    kind: ValueKind::Boolean,
    default: yes,
    clearable: false,
    authority: Authority::Every,
    weakens: Some(switched_off),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The Audit log kind of a Run that switched off a costly per-page feature
/// that is on by default (ADR 0138), which Foxhound's composition records
/// once per run per key.
pub const FEATURE_SWITCHED_OFF: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::AuditKind,
    name: "feature_switched_off",
    description: "A run switched off a per-page feature that is on by default, `provenance.log`, `dataset.records`, `fetch.block_classification`, `crawl.trap_links.avoid` or the browser-fetch of `fetch.http_from` (its value `transport`), once per run per key, with the key, its value, its built-in default and the layer that set it (ADR 0138): no page of the run does that feature's work.",
    arrived_in: ARRIVED_IN,
};

/// The per-page features [`FEATURE_SWITCHED_OFF`] records switched off
/// (ADR 0138).
pub const SWITCHED_OFF_FEATURES: [&Setting; 5] = [
    &PROVENANCE_LOG,
    &DATASET_RECORDS,
    &FETCH_BLOCK_CLASSIFICATION,
    &FETCH_HTTP_FROM,
    &CRAWL_TRAP_LINKS_AVOID,
];

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        PAID_FETCH_DOMAINS,
        PAID_FETCH_MAX_PRICE_PER_PAGE,
        PAID_FETCH_EXCHANGE_RATES,
        PAID_FETCH_CHAIN_RPC_ENDPOINTS,
        DELIVERY_WRITE_IDS_AND_EPOCHS,
        DELIVERY_REPORT_GUARANTEE_CLASS,
        POLITENESS_DOMAIN_CONCURRENCY,
        POLITENESS_DOMAIN_DELAY,
        POLITENESS_IP_CONCURRENCY,
        POLITENESS_DOMAIN_ADAPTIVE_DELAY,
        POLITENESS_DOMAIN_RATE,
        POLITENESS_DOMAIN_BURST,
        POLITENESS_BACKOFF_ENABLED,
        POLITENESS_BACKOFF_INITIAL,
        POLITENESS_BACKOFF_MAX,
        POLITENESS_RETRY_AFTER_MAX,
        SITE_PREFERENCES_ROBOTS_TXT_USER_AGENT,
        SITE_PREFERENCES_RESPECT_ROBOTS_TXT,
        SITE_PREFERENCES_MARK_ROBOTS_TXT_IGNORED,
        SITE_PREFERENCES_MAX_CRAWL_DELAY,
        PROVENANCE_LOG,
        DATASET_RECORDS,
        FETCH_BLOCK_CLASSIFICATION,
    ],
    hook_stages: &[],
    shared_type_values: &[FEATURE_SWITCHED_OFF],
};
