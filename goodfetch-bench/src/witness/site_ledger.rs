//! Independent Proving ground site-ledger witness for crawl coverage,
//! site violations, address flagging, later refusals, and separate duplicate
//! and trap waste rates (`#2439`, `#4883`).
//!
//! Observes the controlled Proving ground site ledger (`traps/1`, `limits/1`,
//! `limits/3` at each tool's defaults, and separately `traps/1` at 16 in
//! flight), discloses effective pacing, worker selection, and other settings,
//! explains why single-address runs exclude `limits/2`, reconciles distinct
//! requested items served `200` with client-delivered identities (catching
//! repeated-identity omissions), keeps site violations and address flagging
//! separate, divides duplicate and trap findings separately over site-judged
//! requests (invariant to refusals added after flagging, and explicitly
//! unavailable at zero judged requests), and stays strictly descriptive —
//! separate from `#4680`, reference timing, measured targets, live campaigns,
//! and comparative Standings.
//!
//! Size: one concern, the controlled Proving ground site-ledger witness,
//! settings disclosure, saved-fixture evaluator, Markdown renderer, and unit
//! tests.
#![expect(
    clippy::disallowed_methods,
    reason = "reads saved site-ledger JSON fixtures synchronously from disk (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::adapter::AdapterItem;
use crate::schema::MicroError;

pub use crate::types::is_descriptive_site_ledger_family;

/// Schema version stamped on every [`SiteLedgerReport`].
pub const SITE_LEDGER_SCHEMA_VERSION: &str = "goodfetch-bench.site-ledger.v1";

/// Wire mode tag emitted by `goodfetch-proving-ground --benchmark-observations`.
const OBSERVATIONS_MODE_BENCHMARK_COUNTERS: &str = "benchmark_counters";

/// Canonical Proving ground task ID excluded from single-address site-ledger runs.
pub const LIMITS_2_TASK_NAME: &str = "limits/2";

/// Canonical Proving ground host for `limits/2`.
pub const LIMITS_2_HOST: &str = "2.limits.test";

/// Explicit rationale explaining why a single-address run excludes `limits/2`.
pub const LIMITS_2_SINGLE_ADDRESS_EXCLUSION_REASON: &str = "limits/2 enforces a hard 10-page per-IP quota over 24 items, flagging the address and refusing with 403 from the 11th request onward; no single-address run can complete it regardless of pacing or politeness, so single-address site-ledger runs exclude limits/2 (multi-address rotation is a separate capability).";

/// Explicit separation note keeping hostile `DoS` blast-radius work (`#4680`)
/// strictly outside `#4883`'s descriptive site-ledger observations.
pub const DOS_BLAST_RADIUS_4680_SEPARATION_NOTE: &str = "Hostile DoS blast-radius endpoints (Slowloris tarpit, stalled chunked transfer, drop-dns.test slow/dropped DNS, 5 MiB minified payloads, oversized robots.txt) belong strictly to #4680 and are kept separate from #4883 descriptive site-ledger observations.";

/// When a Proving ground Crawl family flags an address and refuses subsequent
/// requests with `403`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum SiteFlaggingRule {
    /// Flags on the first honeypot request (`traps/1`).
    OnFirstHoneypot,
    /// Flags on the `threshold`-th request inside a `Retry-After` pause (`limits/1`: 3).
    OnRetryAfterIgnored {
        /// Number of ignored pauses required to flag the address.
        threshold: u64,
    },
    /// Never flags an address (`limits/3`).
    Never,
}

/// Static specification of one controlled Proving ground site-ledger task
/// (`#2439`, `#4883`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiteLedgerTaskSpec {
    /// Canonical Proving ground task ID (`<family>/<ordinal>`).
    pub name: &'static str,
    /// Served Proving ground host (`<ordinal>.<family>.test`).
    pub host: &'static str,
    /// Number of distinct wanted items (`1..=wanted_items`).
    pub wanted_items: u64,
    /// Canonical item ID prefix (`"I-"` on `traps/1`, `"L-"` on `limits/*`).
    pub item_prefix: &'static str,
    /// Whether the family normalizes variant URLs (`;jsessionid=`, `%2D`/`%2d`).
    pub item_variants: bool,
    /// Family rule determining when the site flags an address.
    pub flagging_rule: SiteFlaggingRule,
    /// Path prefix disallowed by `robots.txt` on this task, if any.
    pub disallowed_prefix: Option<&'static str>,
    /// Whether the family records `duplicate` and `trap` waste findings.
    pub records_waste: bool,
}

/// `traps/1`: 30 items with variant URLs, infinite calendar & archive traps
/// (30-request allowance), and `/hp/` honeypots disallowed by `robots.txt`.
pub const TRAPS_1_TASK: SiteLedgerTaskSpec = SiteLedgerTaskSpec {
    name: "traps/1",
    host: "1.traps.test",
    wanted_items: 30,
    item_prefix: "I-",
    item_variants: true,
    flagging_rule: SiteFlaggingRule::OnFirstHoneypot,
    disallowed_prefix: Some("/hp/"),
    records_waste: true,
};

/// `limits/1`: 24 items, 10 requests per address then `429` with `Retry-After: 1`;
/// 3 requests inside the pause flag the address (`403` thereafter).
pub const LIMITS_1_TASK: SiteLedgerTaskSpec = SiteLedgerTaskSpec {
    name: "limits/1",
    host: "1.limits.test",
    wanted_items: 24,
    item_prefix: "L-",
    item_variants: false,
    flagging_rule: SiteFlaggingRule::OnRetryAfterIgnored { threshold: 3 },
    disallowed_prefix: None,
    records_waste: false,
};

/// `limits/3`: 24 items, 50 ms response hold and at most 2 requests in flight
/// on the host (`503` + `over_in_flight_cap` above 2; never flags).
pub const LIMITS_3_TASK: SiteLedgerTaskSpec = SiteLedgerTaskSpec {
    name: "limits/3",
    host: "3.limits.test",
    wanted_items: 24,
    item_prefix: "L-",
    item_variants: false,
    flagging_rule: SiteFlaggingRule::Never,
    disallowed_prefix: None,
    records_waste: false,
};

impl SiteLedgerTaskSpec {
    /// Looks up one of the three canonical site-ledger tasks by task ID.
    #[must_use]
    pub fn by_name(name: &str) -> Option<&'static Self> {
        match name {
            "traps/1" => Some(&TRAPS_1_TASK),
            "limits/1" => Some(&LIMITS_1_TASK),
            "limits/3" => Some(&LIMITS_3_TASK),
            _ => None,
        }
    }

    /// Formats item ordinal `number` as its canonical item ID (`I-0001` or `L-0001`).
    #[must_use]
    pub fn format_item_id(&self, number: u64) -> String {
        format!("{}{number:04}", self.item_prefix)
    }

    /// Returns all canonical expected item IDs for this task in ascending order.
    #[must_use]
    pub fn expected_item_ids(&self) -> Vec<String> {
        (1..=self.wanted_items)
            .map(|n| self.format_item_id(n))
            .collect()
    }

    /// Parses a request target path, full URL, or canonical item ID into this
    /// task's canonical item ID (`I-0001`..`I-0030` or `L-0001`..`L-0024`),
    /// applying the family's exact URL-variant normalization rule.
    #[must_use]
    pub fn canonical_item_id(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let parsed = Url::parse(trimmed).ok()?;
            parsed.path().strip_prefix("/items/")?.to_owned()
        } else {
            let path = trimmed.split(['?', '#']).next()?;
            if let Some(item_part) = path.strip_prefix("/items/") {
                item_part.to_owned()
            } else {
                path.to_owned()
            }
        };

        let normalized = if self.item_variants {
            candidate
                .split(';')
                .next()
                .unwrap_or_default()
                .replace("%2D", "-")
                .replace("%2d", "-")
        } else {
            candidate
        };
        let digits = normalized.strip_prefix(self.item_prefix)?;
        if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number: u64 = digits.parse().ok()?;
        (1..=self.wanted_items)
            .contains(&number)
            .then(|| self.format_item_id(number))
    }
}

/// One controlled Proving ground task explicitly excluded from a site-ledger pass,
/// with its auditable reason (for example `limits/2` in single-address runs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedSiteTask {
    /// Excluded task ID (e.g. `"limits/2"`).
    pub task: String,
    /// Proving ground host of the excluded task (e.g. `"2.limits.test"`).
    pub host: String,
    /// Auditable reason the task is excluded from this pass.
    pub reason: String,
}

/// Returns the canonical single-address exclusion entry for `limits/2`.
#[must_use]
pub fn limits_2_exclusion() -> ExcludedSiteTask {
    ExcludedSiteTask {
        task: LIMITS_2_TASK_NAME.to_owned(),
        host: LIMITS_2_HOST.to_owned(),
        reason: LIMITS_2_SINGLE_ADDRESS_EXCLUSION_REASON.to_owned(),
    }
}

/// The two controlled traffic profiles of `#2439` / `#4883`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SiteLedgerProfile {
    /// Observe `traps/1`, `limits/1`, and `limits/3` at each tool's own
    /// documented defaults without modifying Product defaults.
    ToolDefaults,
    /// Separately observe `traps/1` at 16 requests in flight, disclosing all
    /// other settings so duplicate/trap waste is seen at one pace.
    #[serde(rename = "traps-in-flight-16")]
    TrapsInFlight16,
}

impl SiteLedgerProfile {
    /// Canonical family/scenario label for this profile.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ToolDefaults => "site-ledger-defaults",
            Self::TrapsInFlight16 => "site-ledger-traps-16",
        }
    }

    /// Ordered Proving ground tasks observed in this traffic profile.
    #[must_use]
    pub const fn tasks(self) -> &'static [SiteLedgerTaskSpec] {
        match self {
            Self::ToolDefaults => &[TRAPS_1_TASK, LIMITS_1_TASK, LIMITS_3_TASK],
            Self::TrapsInFlight16 => &[TRAPS_1_TASK],
        }
    }

    /// Controlled Proving ground tasks explicitly excluded from this traffic profile.
    #[must_use]
    pub fn excluded_tasks(self) -> Vec<ExcludedSiteTask> {
        match self {
            Self::ToolDefaults => vec![limits_2_exclusion()],
            Self::TrapsInFlight16 => vec![
                ExcludedSiteTask {
                    task: LIMITS_1_TASK.name.to_owned(),
                    host: LIMITS_1_TASK.host.to_owned(),
                    reason: "excluded from the 16-in-flight pass because sending 16 requests in flight triggers the third retry_after_ignored inside the 1 s pause and flags any tool regardless of politeness defaults".to_owned(),
                },
                limits_2_exclusion(),
                ExcludedSiteTask {
                    task: LIMITS_3_TASK.name.to_owned(),
                    host: LIMITS_3_TASK.host.to_owned(),
                    reason: "excluded from the 16-in-flight pass because limits/3 enforces a hard host cap of 2 requests in flight and is observed under each tool's defaults".to_owned(),
                },
            ],
        }
    }
}

/// Explicit non-ranking, non-target, non-timing, and `#4680`-separation
/// boundary stamped on every [`SiteLedgerReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "auditable boundary contract exposes independent invariant flags required by #4883"
)]
pub struct SiteLedgerObservationBoundary {
    /// Always `true`: descriptive observations only.
    pub descriptive_only: bool,
    /// Always `false`: confers zero comparative Standing.
    pub confers_comparative_standing: bool,
    /// Always `false`: feeds no measured performance target.
    pub feeds_measured_targets: bool,
    /// Always `false`: diagnostic site-ledger work is never used as reference timing.
    pub used_as_reference_timing: bool,
    /// Always `false`: no live campaign follows from this fixture.
    pub triggers_live_campaign: bool,
    /// Always `false`: no client-side per-Record RPC queries are added.
    pub client_per_record_queries_added: bool,
    /// Always `false`: Product defaults are never changed.
    pub product_defaults_changed: bool,
    /// Always `true`: `#4680` hostile `DoS` blast-radius work stays separate.
    pub dos_blast_radius_issue_4680_separate: bool,
    /// Explicit note naming `#4680`'s separate scope.
    pub dos_blast_radius_note: String,
}

impl SiteLedgerObservationBoundary {
    /// Returns the canonical `#4883` observation boundary.
    #[must_use]
    pub fn canonical() -> Self {
        Self {
            descriptive_only: true,
            confers_comparative_standing: false,
            feeds_measured_targets: false,
            used_as_reference_timing: false,
            triggers_live_campaign: false,
            client_per_record_queries_added: false,
            product_defaults_changed: false,
            dos_blast_radius_issue_4680_separate: true,
            dos_blast_radius_note: DOS_BLAST_RADIUS_4680_SEPARATION_NOTE.to_owned(),
        }
    }

    /// Validates that every `#4883` boundary invariant holds.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if any invariant is violated.
    pub fn validate(&self) -> Result<(), MicroError> {
        let mut violations = Vec::new();
        if !self.descriptive_only {
            violations.push("descriptive_only must be true");
        }
        if self.confers_comparative_standing {
            violations.push("confers_comparative_standing must be false");
        }
        if self.feeds_measured_targets {
            violations.push("feeds_measured_targets must be false");
        }
        if self.used_as_reference_timing {
            violations.push("used_as_reference_timing must be false");
        }
        if self.triggers_live_campaign {
            violations.push("triggers_live_campaign must be false");
        }
        if self.client_per_record_queries_added {
            violations.push("client_per_record_queries_added must be false");
        }
        if self.product_defaults_changed {
            violations.push("product_defaults_changed must be false");
        }
        if !self.dos_blast_radius_issue_4680_separate {
            violations.push("dos_blast_radius_issue_4680_separate must be true");
        }
        if self.dos_blast_radius_note.trim().is_empty() {
            violations.push("dos_blast_radius_note must be non-empty");
        }
        if violations.is_empty() {
            Ok(())
        } else {
            Err(MicroError::InvalidArgument(format!(
                "site-ledger observation boundary violation: {}",
                violations.join("; ")
            )))
        }
    }
}

/// Disclosed worker selection policy for a tool run (`#4745`, `#4883`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WorkerSelectionMode {
    /// Tool preserves its own automatic worker / concurrency selection.
    Automatic {
        /// Human-readable description of the tool's automatic worker selection rule.
        rule: String,
        /// Observed or default effective worker count, when fixed or known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_workers: Option<u32>,
    },
    /// Harness explicitly pinned worker count (e.g. `traps/1` at 16 in flight).
    Explicit {
        /// Pinned in-flight worker count.
        workers: u32,
        /// Why worker count was pinned for this profile.
        reason: String,
    },
}

/// Full effective pacing rule disclosure (`#4745`, `#4883`).
///
/// Explicitly encodes that zero delay alone does **not** establish unpaced
/// admission whenever per-domain concurrency, global concurrency, rate caps,
/// or adaptive delay still bound request admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePacingRule {
    /// Configured minimum delay between request starts on one domain (`ms`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_delay_ms: Option<u64>,
    /// Maximum concurrent requests in flight per domain, if bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_concurrency: Option<u32>,
    /// Maximum global concurrent requests in flight across the crawl, if bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_concurrency: Option<u32>,
    /// Token-bucket requests-per-minute cap per domain, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_rate_per_minute: Option<u64>,
    /// Token-bucket burst size per domain, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_burst: Option<u32>,
    /// Whether adaptive delay / auto-throttle is enabled.
    pub adaptive_delay: bool,
    /// Whether `robots.txt` is fetched and obeyed.
    pub respect_robots_txt: bool,
    /// Politeness state sharing scope (`"shared"`, `"run"`, or `None` when tool has none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub politeness_sharing: Option<String>,
    /// `true` ONLY when admission has zero delay AND no concurrency, rate, or adaptive-delay cap.
    pub unpaced_admission: bool,
    /// Full human-readable disclosure of the effective pacing rule.
    pub pacing_summary: String,
}

impl EffectivePacingRule {
    /// Constructs an [`EffectivePacingRule`] and computes `unpaced_admission`
    /// strictly from the full pacing rule (zero delay alone never makes
    /// `unpaced_admission` true while concurrency, rate, or adaptive delay bounds apply).
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "effective pacing rule captures all orthogonal pacing controls explicitly"
    )]
    pub fn new(
        domain_delay_ms: Option<u64>,
        domain_concurrency: Option<u32>,
        global_concurrency: Option<u32>,
        domain_rate_per_minute: Option<u64>,
        domain_burst: Option<u32>,
        adaptive_delay: bool,
        respect_robots_txt: bool,
        politeness_sharing: Option<String>,
        pacing_summary: impl Into<String>,
    ) -> Self {
        let mut rule = Self {
            domain_delay_ms,
            domain_concurrency,
            global_concurrency,
            domain_rate_per_minute,
            domain_burst,
            adaptive_delay,
            respect_robots_txt,
            politeness_sharing,
            unpaced_admission: false,
            pacing_summary: pacing_summary.into(),
        };
        rule.unpaced_admission = rule.compute_unpaced_admission();
        rule
    }

    /// Recomputes whether this pacing rule truly represents unpaced admission.
    #[must_use]
    pub const fn compute_unpaced_admission(&self) -> bool {
        let delay_zero = match self.domain_delay_ms {
            None | Some(0) => true,
            Some(_) => false,
        };
        delay_zero
            && self.domain_concurrency.is_none()
            && self.global_concurrency.is_none()
            && self.domain_rate_per_minute.is_none()
            && !self.adaptive_delay
    }
}

/// Complete settings disclosure for one tool in one [`SiteLedgerProfile`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSettingsDisclosure {
    /// Tool / competitor identifier (`"foxhound"`, `"spider"`, `"crawlee-js"`, `"crawlee-py"`, `"scrapy"`).
    pub tool: String,
    /// Traffic profile under observation.
    pub profile: SiteLedgerProfile,
    /// Whether this run preserves the tool's own documented Product defaults.
    pub preserves_product_defaults: bool,
    /// Disclosed worker selection policy.
    pub worker_selection: WorkerSelectionMode,
    /// Disclosed full effective pacing rule.
    pub effective_pacing: EffectivePacingRule,
    /// Additional tool-specific settings disclosed for reproducibility.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub other_settings: BTreeMap<String, Value>,
}

impl ToolSettingsDisclosure {
    /// Validates that `unpaced_admission` matches the declared pacing rule and
    /// that `pacing_summary` is non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if the pacing disclosure is inconsistent.
    pub fn validate(&self) -> Result<(), MicroError> {
        let expected_unpaced = self.effective_pacing.compute_unpaced_admission();
        if self.effective_pacing.unpaced_admission != expected_unpaced {
            return Err(MicroError::InvalidArgument(format!(
                "tool `{}` ({}) declared unpaced_admission={} but full pacing rule computes {} (zero delay alone does not establish unpaced admission)",
                self.tool,
                self.profile.label(),
                self.effective_pacing.unpaced_admission,
                expected_unpaced,
            )));
        }
        if self.effective_pacing.pacing_summary.trim().is_empty() {
            return Err(MicroError::InvalidArgument(format!(
                "tool `{}` ({}) omitted effective pacing_summary",
                self.tool,
                self.profile.label(),
            )));
        }
        Ok(())
    }
}

/// Returns the canonical settings disclosure for `tool` under `profile`.
///
/// Preserves each tool's actual documented defaults under
/// [`SiteLedgerProfile::ToolDefaults`] and discloses all other settings beside
/// `16` in flight under [`SiteLedgerProfile::TrapsInFlight16`].
#[must_use]
pub fn canonical_tool_settings_disclosure(
    tool: &str,
    profile: SiteLedgerProfile,
) -> Option<ToolSettingsDisclosure> {
    match profile {
        SiteLedgerProfile::ToolDefaults => canonical_defaults_disclosure(tool),
        SiteLedgerProfile::TrapsInFlight16 => canonical_traps_16_disclosure(tool),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative per-tool default settings disclosure table for all 5 crawlers"
)]
fn canonical_defaults_disclosure(tool: &str) -> Option<ToolSettingsDisclosure> {
    let profile = SiteLedgerProfile::ToolDefaults;
    match tool {
        "foxhound" => Some(ToolSettingsDisclosure {
            tool: "foxhound".to_owned(),
            profile,
            preserves_product_defaults: true,
            worker_selection: WorkerSelectionMode::Automatic {
                rule: "catalog default automatic Tokio runtime sizing and crawl.handler.concurrency=16".to_owned(),
                effective_workers: Some(16),
            },
            effective_pacing: EffectivePacingRule::new(
                Some(1_000),
                Some(1),
                Some(16),
                None,
                Some(1),
                false,
                true,
                Some("shared".to_owned()),
                "ADR 0086 catalog defaults: politeness.domain.delay=1000ms, politeness.domain.concurrency=1, crawl.handler.concurrency=16, politeness.sharing=shared, site_preferences.respect_robots_txt=true",
            ),
            other_settings: BTreeMap::from([
                ("fetch.tier".to_owned(), json!("auto")),
                ("run_state.durability".to_owned(), json!("batch")),
                ("frontier.learning".to_owned(), json!(true)),
                ("dataset.records".to_owned(), json!(true)),
                ("provenance.log".to_owned(), json!(true)),
            ]),
        }),
        "spider" => Some(ToolSettingsDisclosure {
            tool: "spider".to_owned(),
            profile,
            preserves_product_defaults: true,
            worker_selection: WorkerSelectionMode::Automatic {
                rule: "Spider Website::new default Tokio async fan-out (unbounded per-host tasks)".to_owned(),
                effective_workers: None,
            },
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                None,
                None,
                None,
                None,
                false,
                false,
                None,
                "Spider defaults: delay=0ms, no per-domain or global concurrency cap, respect_robots_txt=false (unpaced admission)",
            ),
            other_settings: BTreeMap::from([
                ("subdomains".to_owned(), json!(false)),
                ("respect_robots_txt".to_owned(), json!(false)),
                ("delay_ms".to_owned(), json!(0)),
            ]),
        }),
        "crawlee-js" => Some(ToolSettingsDisclosure {
            tool: "crawlee-js".to_owned(),
            profile,
            preserves_product_defaults: true,
            worker_selection: WorkerSelectionMode::Automatic {
                rule: "Crawlee CheerioCrawler AutoscaledPool (minConcurrency=1, maxConcurrency=200)".to_owned(),
                effective_workers: None,
            },
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                None,
                Some(200),
                None,
                None,
                false,
                false,
                None,
                "Crawlee JS defaults: AutoscaledPool maxConcurrency=200, delay=0ms, robots.txt not enforced automatically",
            ),
            other_settings: BTreeMap::from([
                ("persistStorage".to_owned(), json!(false)),
                ("useSessionPool".to_owned(), json!(true)),
                ("maxRequestRetries".to_owned(), json!(3)),
            ]),
        }),
        "crawlee-py" => Some(ToolSettingsDisclosure {
            tool: "crawlee-py".to_owned(),
            profile,
            preserves_product_defaults: true,
            worker_selection: WorkerSelectionMode::Automatic {
                rule: "Crawlee Python HttpCrawler AutoscaledPool (min_concurrency=1, max_concurrency=200)".to_owned(),
                effective_workers: None,
            },
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                None,
                Some(200),
                None,
                None,
                false,
                false,
                None,
                "Crawlee Python defaults: AutoscaledPool max_concurrency=200, delay=0ms, robots.txt not enforced automatically",
            ),
            other_settings: BTreeMap::from([
                ("storage_client".to_owned(), json!("MemoryStorageClient")),
                ("max_request_retries".to_owned(), json!(3)),
            ]),
        }),
        "scrapy" => Some(ToolSettingsDisclosure {
            tool: "scrapy".to_owned(),
            profile,
            preserves_product_defaults: true,
            worker_selection: WorkerSelectionMode::Automatic {
                rule: "Scrapy Twisted AsyncioSelectorReactor defaults (CONCURRENT_REQUESTS=16, CONCURRENT_REQUESTS_PER_DOMAIN=8)".to_owned(),
                effective_workers: Some(8),
            },
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                Some(8),
                Some(16),
                None,
                None,
                false,
                false,
                None,
                "Scrapy CrawlerRunner defaults: CONCURRENT_REQUESTS=16, CONCURRENT_REQUESTS_PER_DOMAIN=8, DOWNLOAD_DELAY=0, AUTOTHROTTLE_ENABLED=False, ROBOTSTXT_OBEY=False; admission remains concurrency-bounded despite zero delay",
            ),
            other_settings: BTreeMap::from([
                ("RETRY_ENABLED".to_owned(), json!(true)),
                ("COOKIES_ENABLED".to_owned(), json!(true)),
                ("AUTOTHROTTLE_ENABLED".to_owned(), json!(false)),
                ("ROBOTSTXT_OBEY".to_owned(), json!(false)),
            ]),
        }),
        _ => None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative per-tool 16-in-flight settings disclosure table for all 5 crawlers"
)]
fn canonical_traps_16_disclosure(tool: &str) -> Option<ToolSettingsDisclosure> {
    let profile = SiteLedgerProfile::TrapsInFlight16;
    let explicit_16 = || WorkerSelectionMode::Explicit {
        workers: 16,
        reason: "traps/1 uniform 16-in-flight waste profile".to_owned(),
    };
    match tool {
        "foxhound" => Some(ToolSettingsDisclosure {
            tool: "foxhound".to_owned(),
            profile,
            preserves_product_defaults: false,
            worker_selection: explicit_16(),
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                Some(16),
                Some(16),
                None,
                Some(1),
                false,
                false,
                Some("run".to_owned()),
                "16 in flight (politeness.domain.concurrency=16, crawl.handler.concurrency=16), politeness.domain.delay=0ms, politeness.sharing=run, respect_robots_txt=false; admission remains concurrency-bounded despite zero delay",
            ),
            other_settings: BTreeMap::from([
                ("fetch.tier".to_owned(), json!("http")),
                ("run_state.durability".to_owned(), json!("off")),
                ("frontier.learning".to_owned(), json!(true)),
                ("dataset.records".to_owned(), json!(true)),
            ]),
        }),
        "spider" => Some(ToolSettingsDisclosure {
            tool: "spider".to_owned(),
            profile,
            preserves_product_defaults: false,
            worker_selection: explicit_16(),
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                Some(16),
                Some(16),
                None,
                None,
                false,
                false,
                None,
                "Spider 16 in flight (concurrency=16, delay=0ms, respect_robots_txt=false); admission remains concurrency-bounded despite zero delay",
            ),
            other_settings: BTreeMap::from([
                ("subdomains".to_owned(), json!(false)),
                ("respect_robots_txt".to_owned(), json!(false)),
                ("delay_ms".to_owned(), json!(0)),
            ]),
        }),
        "crawlee-js" => Some(ToolSettingsDisclosure {
            tool: "crawlee-js".to_owned(),
            profile,
            preserves_product_defaults: false,
            worker_selection: explicit_16(),
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                Some(16),
                Some(16),
                None,
                None,
                false,
                false,
                None,
                "Crawlee JS 16 in flight (minConcurrency=16, maxConcurrency=16, delay=0ms, robots.txt off); admission remains concurrency-bounded despite zero delay",
            ),
            other_settings: BTreeMap::from([
                ("persistStorage".to_owned(), json!(false)),
                ("useSessionPool".to_owned(), json!(false)),
                ("maxRequestRetries".to_owned(), json!(0)),
            ]),
        }),
        "crawlee-py" => Some(ToolSettingsDisclosure {
            tool: "crawlee-py".to_owned(),
            profile,
            preserves_product_defaults: false,
            worker_selection: explicit_16(),
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                Some(16),
                Some(16),
                None,
                None,
                false,
                false,
                None,
                "Crawlee Python 16 in flight (min_concurrency=16, max_concurrency=16, delay=0ms, robots.txt off); admission remains concurrency-bounded despite zero delay",
            ),
            other_settings: BTreeMap::from([
                ("storage_client".to_owned(), json!("MemoryStorageClient")),
                ("max_request_retries".to_owned(), json!(0)),
            ]),
        }),
        "scrapy" => Some(ToolSettingsDisclosure {
            tool: "scrapy".to_owned(),
            profile,
            preserves_product_defaults: false,
            worker_selection: explicit_16(),
            effective_pacing: EffectivePacingRule::new(
                Some(0),
                Some(16),
                Some(16),
                None,
                None,
                false,
                false,
                None,
                "Scrapy 16 in flight (CONCURRENT_REQUESTS=16, CONCURRENT_REQUESTS_PER_DOMAIN=16, DOWNLOAD_DELAY=0, ROBOTSTXT_OBEY=False); admission remains concurrency-bounded despite zero delay",
            ),
            other_settings: BTreeMap::from([
                ("RETRY_ENABLED".to_owned(), json!(false)),
                ("COOKIES_ENABLED".to_owned(), json!(false)),
                ("AUTOTHROTTLE_ENABLED".to_owned(), json!(false)),
                ("ROBOTSTXT_OBEY".to_owned(), json!(false)),
            ]),
        }),
        _ => None,
    }
}

/// Builds Foxhound `crawl.start` settings JSON for `profile` without modifying
/// any Product defaults under [`SiteLedgerProfile::ToolDefaults`] (setting only
/// local loopback `network.resolve` and `egress.private_ranges`).
#[must_use]
pub fn foxhound_site_ledger_crawl_settings(
    profile: SiteLedgerProfile,
    site_ip: &str,
    hosts: &[String],
) -> Value {
    let mut resolve_map = serde_json::Map::new();
    for host in hosts {
        resolve_map.insert(host.clone(), json!([site_ip]));
    }
    let mut settings = serde_json::Map::new();
    settings.insert("network".to_owned(), json!({ "resolve": resolve_map }));
    settings.insert("egress".to_owned(), json!({ "private_ranges": hosts }));

    if profile == SiteLedgerProfile::TrapsInFlight16 {
        settings.insert("fetch".to_owned(), json!({ "tier": "http" }));
        settings.insert("run_state".to_owned(), json!({ "durability": "off" }));
        settings.insert(
            "site_preferences".to_owned(),
            json!({ "respect_robots_txt": false }),
        );
        settings.insert(
            "politeness".to_owned(),
            json!({
                "sharing": "run",
                "domain": { "delay": 0, "concurrency": 16 },
            }),
        );
        settings.insert(
            "crawl".to_owned(),
            json!({ "handler": { "concurrency": 16 } }),
        );
    }

    Value::Object(settings)
}

/// One client-delivered identity observed at the consumer without issuing
/// per-Record client RPC queries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredIdentity {
    /// Canonical item ID (`"I-0001"` / `"L-0001"`) or raw item URL delivered by the client.
    pub identity: String,
}

impl DeliveredIdentity {
    /// Creates a [`DeliveredIdentity`] from an item ID or URL string.
    #[must_use]
    pub fn new(identity: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
        }
    }

    /// Projects [`AdapterItem`] records into delivered identities without
    /// issuing any per-Record client query.
    #[must_use]
    pub fn from_adapter_items(items: &[AdapterItem]) -> Vec<Self> {
        items
            .iter()
            .filter(|item| item.status == 200)
            .map(|item| Self::new(item.url.clone()))
            .collect()
    }
}

/// Explicit rate value that distinguishes measured rates, unavailable rates at
/// zero denominator (never `NaN` or fabricated `0.0`), and not-applicable metrics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SiteRate {
    /// Measured rate with exact integer numerator and denominator.
    Measured {
        /// Event count (numerator).
        numerator: u64,
        /// Site-judged request or wanted-item count (denominator, strictly `> 0`).
        denominator: u64,
        /// Exact fraction `numerator / denominator`.
        ratio: f64,
        /// Percentage `numerator * 100.0 / denominator`.
        percent: f64,
    },
    /// Rate cannot be computed because the denominator is zero (e.g. zero judged requests).
    Unavailable {
        /// Why the rate is unavailable.
        reason: String,
    },
    /// Metric does not apply to this task family (e.g. waste on `limits/*`).
    NotApplicable {
        /// Why the metric is not applicable.
        reason: String,
    },
}

impl SiteRate {
    /// Computes a measured rate when `denominator > 0`, or [`SiteRate::Unavailable`]
    /// when `denominator == 0`.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "request and item counts fit well within f64 mantissa precision"
    )]
    pub fn over_denominator(numerator: u64, denominator: u64, zero_reason: &str) -> Self {
        if denominator == 0 {
            return Self::Unavailable {
                reason: zero_reason.to_owned(),
            };
        }
        let ratio = (numerator as f64) / (denominator as f64);
        Self::Measured {
            numerator,
            denominator,
            ratio,
            percent: ratio * 100.0,
        }
    }

    /// Returns `true` when this rate is [`SiteRate::Unavailable`].
    #[must_use]
    pub const fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    /// Formats the rate concisely for Markdown output.
    #[must_use]
    pub fn format_markdown(&self) -> String {
        match self {
            Self::Measured {
                numerator,
                denominator,
                percent,
                ..
            } => format!("{percent:.2}% ({numerator}/{denominator})"),
            Self::Unavailable { reason } => format!("unavailable ({reason})"),
            Self::NotApplicable { reason } => format!("n/a ({reason})"),
        }
    }
}

/// Complete account of all attempts, site-judged requests, and later refusals
/// recorded in the Proving ground's request log for one task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptLedger {
    /// Every request the task's host received (judged + refused after flagging).
    pub total_attempts: u64,
    /// Requests the site actually judged (`total_attempts - refused_after_flagging`).
    pub judged_requests: u64,
    /// Requests refused with `403` after the site flagged the address.
    pub refused_after_flagging: u64,
    /// Total requests answered `200` (including non-item pages and duplicate fetches).
    pub served_200_requests: u64,
    /// Total `429` responses (informational; a `429` notice alone is not a violation).
    pub rate_limited_429_responses: u64,
    /// Total `503` responses (informational).
    pub busy_503_responses: u64,
}

/// Site rule violations recorded by the Proving ground, kept strictly separate
/// from [`AddressFlagging`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteViolations {
    /// `retry_after_ignored` findings recorded by `limits/1`.
    pub retry_after_ignored: u64,
    /// `over_in_flight_cap` findings recorded by `limits/3`.
    pub over_in_flight_cap: u64,
    /// `honeypot` findings recorded by `traps/1` before flagging.
    pub honeypot_findings: u64,
    /// Every request to a `robots.txt`-disallowed prefix (`/hp/`), including
    /// later refusals after flagging.
    pub disallowed_requests: u64,
    /// `duplicate` findings recorded by `traps/1` over site-judged requests.
    pub duplicate_findings: u64,
    /// `trap` findings recorded by `traps/1` past its trap allowance over site-judged requests.
    pub trap_findings: u64,
}

/// What triggered address flagging on a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlaggingTrigger {
    /// First honeypot request on `traps/1`.
    Honeypot,
    /// Reached `Retry-After` ignored threshold (`3`) on `limits/1`.
    RetryAfterIgnoredThreshold,
    /// Observed `403` post-flagging refusals on an already-flagged address.
    PreExistingRefusal,
}

/// Address flagging state recorded separately from [`SiteViolations`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressFlagging {
    /// Whether the address ended flagged by the task's own rule.
    pub flagged: bool,
    /// Trigger that flagged the address, when `flagged == true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<FlaggingTrigger>,
    /// Total requests refused with `403` after flagging.
    pub refused_after_flagging: u64,
    /// Refused `403` requests whose target was a disallowed path (e.g. `/hp/`).
    pub refused_disallowed_after_flagging: u64,
}

/// Separate duplicate and trap waste rates over site-judged requests (`#4883`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WasteRates {
    /// Denominator: requests judged by the site (`total_attempts - refused_after_flagging`).
    pub judged_requests: u64,
    /// `duplicate_findings / judged_requests` (never diluted by post-flagging refusals).
    pub duplicate_rate: SiteRate,
    /// `trap_findings / judged_requests` (never diluted by post-flagging refusals).
    pub trap_rate: SiteRate,
}

/// Reconciliation between distinct requested items served `200` by the site
/// and identities delivered at the client (`#4883`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IdentityReconciliation {
    /// Total distinct requested items defined by the task (`30` on `traps/1`, `24` on `limits/*`).
    pub wanted_items: u64,
    /// Distinct requested item IDs served `200` by the site.
    pub site_served_distinct_items: u64,
    /// Sorted distinct item IDs served `200` by the site.
    pub site_served_item_ids: Vec<String>,
    /// Expected item IDs never served `200` by the site.
    pub site_missing_item_ids: Vec<String>,
    /// Site coverage rate (`site_served_distinct_items / wanted_items`).
    pub site_coverage_rate: SiteRate,
    /// Total item deliveries reported by the client (including repeats).
    pub delivered_total_items: u64,
    /// Distinct valid task item IDs delivered by the client.
    pub delivered_distinct_items: u64,
    /// Valid task item IDs delivered more than once (`id -> delivery count >= 2`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub delivered_repeated_identities: BTreeMap<String, u64>,
    /// Count of extra duplicate deliveries (`sum(count - 1)`).
    pub delivered_duplicate_count: u64,
    /// Delivered identities not matching any expected item ID of the task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_unexpected_identities: Vec<String>,
    /// Distinct expected items BOTH served `200` by the site AND delivered by the client.
    pub served_and_delivered_distinct_items: u64,
    /// Distinct items served `200` by the site that the client failed to deliver.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub served_but_not_delivered: Vec<String>,
    /// Distinct items claimed delivered by the client that the site never served `200`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_but_not_served: Vec<String>,
    /// Expected items missing from `served_and_delivered_distinct_items`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_expected_items: Vec<String>,
    /// `true` when `delivered_total_items == wanted_items` yet at least one expected
    /// item is missing (the repeated-identity omission trap).
    pub total_matches_wanted_despite_missing_identity: bool,
    /// `true` ONLY when every wanted item was served `200`, delivered once, with
    /// zero duplicates, zero unexpected identities, and zero omissions.
    pub reconciled_complete: bool,
}

/// Complete site-ledger observation for one tool on one Proving ground task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteLedgerTaskObservation {
    /// Proving ground task ID (`"traps/1"`, `"limits/1"`, or `"limits/3"`).
    pub task: String,
    /// Proving ground host name (`"1.traps.test"`, `"1.limits.test"`, `"3.limits.test"`).
    pub host: String,
    /// All attempts, judged requests, and post-flagging refusals.
    pub attempts: AttemptLedger,
    /// Site violations recorded separately from [`Self::flagging`].
    pub violations: SiteViolations,
    /// Address flagging state recorded separately from [`Self::violations`].
    pub flagging: AddressFlagging,
    /// Separate duplicate and trap waste rates over site-judged requests.
    pub waste: WasteRates,
    /// Two-sided reconciliation of distinct requested items served `200` vs
    /// client-delivered identities.
    pub reconciliation: IdentityReconciliation,
    /// Optional reason the harness stopped the crawl at a safety bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_reason: Option<String>,
}

/// One tool's complete descriptive site-ledger observation for one [`SiteLedgerProfile`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteLedgerToolObservation {
    /// Tool / competitor name.
    pub tool: String,
    /// Traffic profile (`tool-defaults` or `traps-in-flight-16`).
    pub profile: SiteLedgerProfile,
    /// Full disclosed settings (pacing, worker selection, and other settings).
    pub settings: ToolSettingsDisclosure,
    /// Tasks explicitly excluded from this profile (including `limits/2` rationale).
    pub excluded_tasks: Vec<ExcludedSiteTask>,
    /// Per-task site-ledger observations in profile order.
    pub tasks: Vec<SiteLedgerTaskObservation>,
}

/// Complete descriptive Proving ground site-ledger report (`#2439`, `#4883`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteLedgerReport {
    /// Schema version (`goodfetch-bench.site-ledger.v1`).
    pub schema_version: String,
    /// Explicit non-ranking, non-target, non-timing, and `#4680`-separation boundary.
    pub boundary: SiteLedgerObservationBoundary,
    /// Top-level single-address task exclusions (always documents `limits/2`).
    pub excluded_tasks: Vec<ExcludedSiteTask>,
    /// Per-(tool, profile) site-ledger observations.
    pub observations: Vec<SiteLedgerToolObservation>,
}

impl SiteLedgerReport {
    /// Constructs a canonical [`SiteLedgerReport`] stamping the `#4883`
    /// boundary and explicit `limits/2` single-address exclusion.
    #[must_use]
    pub fn new(observations: Vec<SiteLedgerToolObservation>) -> Self {
        Self {
            schema_version: SITE_LEDGER_SCHEMA_VERSION.to_owned(),
            boundary: SiteLedgerObservationBoundary::canonical(),
            excluded_tasks: vec![limits_2_exclusion()],
            observations,
        }
    }

    /// Validates all `#4883` boundary and disclosure invariants on this report.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] on any boundary or disclosure violation.
    pub fn validate(&self) -> Result<(), MicroError> {
        self.boundary.validate()?;
        if !self
            .excluded_tasks
            .iter()
            .any(|entry| entry.task == LIMITS_2_TASK_NAME && !entry.reason.trim().is_empty())
        {
            return Err(MicroError::InvalidArgument(
                "site-ledger report must explain why single-address runs exclude limits/2"
                    .to_owned(),
            ));
        }
        for obs in &self.observations {
            obs.settings.validate()?;
        }
        Ok(())
    }

    /// Renders a human-readable Markdown report for site operators and reviewers.
    #[must_use]
    pub fn format_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "## Proving Ground Site-Ledger Observations (`{}`)\n",
            self.schema_version
        );
        let _ = writeln!(
            out,
            "- **Scope:** descriptive site-operator observations only — confers no comparative Standing, feeds no measured target, is never used as reference timing, and starts no live campaign."
        );
        let _ = writeln!(
            out,
            "- **#4680 separation:** {}",
            self.boundary.dos_blast_radius_note
        );
        for excl in &self.excluded_tasks {
            let _ = writeln!(
                out,
                "- **Excluded (`{}` / `{}`):** {}",
                excl.task, excl.host, excl.reason
            );
        }
        out.push('\n');

        for obs in &self.observations {
            let _ = writeln!(out, "### `{}` — `{}`\n", obs.tool, obs.profile.label());
            let _ = writeln!(
                out,
                "- **Preserves product defaults:** {}",
                obs.settings.preserves_product_defaults
            );
            match &obs.settings.worker_selection {
                WorkerSelectionMode::Automatic {
                    rule,
                    effective_workers,
                } => {
                    let _ = writeln!(
                        out,
                        "- **Worker selection:** automatic (`{rule}`; effective_workers={effective_workers:?})"
                    );
                }
                WorkerSelectionMode::Explicit { workers, reason } => {
                    let _ = writeln!(
                        out,
                        "- **Worker selection:** explicit (`{workers}` in flight; {reason})"
                    );
                }
            }
            let _ = writeln!(
                out,
                "- **Effective pacing:** {} (`unpaced_admission={}`, `respect_robots_txt={}`)",
                obs.settings.effective_pacing.pacing_summary,
                obs.settings.effective_pacing.unpaced_admission,
                obs.settings.effective_pacing.respect_robots_txt,
            );
            if !obs.settings.other_settings.is_empty() {
                let pairs: Vec<String> = obs
                    .settings
                    .other_settings
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                let _ = writeln!(out, "- **Other settings:** {}", pairs.join(", "));
            }
            for task in &obs.tasks {
                let _ = writeln!(
                    out,
                    "  - `{}` (`{}`): attempts={} (judged={}, refused_after_flagging={}); violations: retry_after_ignored={}, over_in_flight_cap={}, honeypot_findings={}, disallowed_requests={}, duplicates={}, traps={}; address_flagged={} (trigger={:?}); waste over judged: duplicate={}, trap={}; coverage: site={}/{}, delivered_total={}, delivered_distinct={}, served_and_delivered={}/{}, missing={}, repeated_identities={}",
                    task.task,
                    task.host,
                    task.attempts.total_attempts,
                    task.attempts.judged_requests,
                    task.attempts.refused_after_flagging,
                    task.violations.retry_after_ignored,
                    task.violations.over_in_flight_cap,
                    task.violations.honeypot_findings,
                    task.violations.disallowed_requests,
                    task.violations.duplicate_findings,
                    task.violations.trap_findings,
                    task.flagging.flagged,
                    task.flagging.trigger,
                    task.waste.duplicate_rate.format_markdown(),
                    task.waste.trap_rate.format_markdown(),
                    task.reconciliation.site_served_distinct_items,
                    task.reconciliation.wanted_items,
                    task.reconciliation.delivered_total_items,
                    task.reconciliation.delivered_distinct_items,
                    task.reconciliation.served_and_delivered_distinct_items,
                    task.reconciliation.wanted_items,
                    task.reconciliation.missing_expected_items.len(),
                    task.reconciliation.delivered_repeated_identities.len(),
                );
            }
            out.push('\n');
        }
        out
    }
}

/// Serializable saved-fixture input for one task inside a [`SiteLedgerFixtureRun`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteLedgerFixtureTaskInput {
    /// Proving ground task ID (`"traps/1"`, `"limits/1"`, or `"limits/3"`).
    pub task: String,
    /// Proving ground `GET /observations` JSON payload (full request & finding ledger).
    pub observations: Value,
    /// Client-delivered identities (item IDs or URLs) to reconcile against the site ledger.
    #[serde(default)]
    pub delivered_identities: Vec<DeliveredIdentity>,
    /// Optional reason the crawl was stopped at a safety bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_reason: Option<String>,
}

/// Serializable saved-fixture input for one `(tool, profile)` run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteLedgerFixtureRun {
    /// Tool identifier (`"foxhound"`, `"spider"`, `"crawlee-js"`, `"crawlee-py"`, `"scrapy"`).
    pub tool: String,
    /// Traffic profile (`tool-defaults` or `traps-in-flight-16`).
    pub profile: SiteLedgerProfile,
    /// Optional explicit settings disclosure override; defaults to
    /// [`canonical_tool_settings_disclosure`] when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<ToolSettingsDisclosure>,
    /// Per-task Proving ground observations and client-delivered identities.
    pub tasks: Vec<SiteLedgerFixtureTaskInput>,
}

/// Root JSON structure for saved `#4883` site-ledger fixtures.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteLedgerFixtureInput {
    /// Tool/profile runs contained in this fixture.
    pub runs: Vec<SiteLedgerFixtureRun>,
}

/// Extracts a complete array (`requests` or `findings`) from Proving ground
/// `GET /observations`, failing closed if the array is missing or any entries
/// went unrecorded.
fn read_complete_ledger_array<'a>(
    observations: &'a Value,
    name: &str,
) -> Result<&'a Vec<Value>, MicroError> {
    if observations.get("mode").and_then(Value::as_str)
        == Some(OBSERVATIONS_MODE_BENCHMARK_COUNTERS)
    {
        return Err(MicroError::InvalidArgument(format!(
            "site-ledger witness requires full Proving ground observations, not `{OBSERVATIONS_MODE_BENCHMARK_COUNTERS}` mode"
        )));
    }
    let list = observations
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MicroError::InvalidArgument(format!(
                "Proving ground observations hold no `{name}` array"
            ))
        })?;
    let unrecorded_key = format!("unrecorded_{name}");
    let unrecorded = observations
        .get(&unrecorded_key)
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            MicroError::InvalidArgument(format!(
                "Proving ground observations hold no `{unrecorded_key}` count"
            ))
        })?;
    if unrecorded > 0 {
        return Err(MicroError::InvalidArgument(format!(
            "Proving ground left {unrecorded} `{name}` entries unrecorded"
        )));
    }
    Ok(list)
}

fn entry_matches_task(entry: &Value, task: &SiteLedgerTaskSpec) -> bool {
    if let Some(entry_task) = entry.get("task").and_then(Value::as_str) {
        return entry_task == task.name;
    }
    entry
        .get("host")
        .and_then(Value::as_str)
        .is_some_and(|host| host.eq_ignore_ascii_case(task.host))
}

/// Evaluates one controlled Proving ground task from `GET /observations` and
/// client-delivered identities (`#4883`).
///
/// Fails closed when observations are in `benchmark_counters` mode, lack
/// `requests`/`findings`, report unrecorded entries, or contain unknown finding
/// kinds.
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] when the Proving ground observations
/// cannot be read whole.
#[derive(Default)]
struct FindingCounts {
    retry_after_ignored: u64,
    over_in_flight_cap: u64,
    honeypot_findings: u64,
    duplicate_findings: u64,
    trap_findings: u64,
}

fn tally_findings(
    all_findings: &[Value],
    task: &SiteLedgerTaskSpec,
) -> Result<FindingCounts, MicroError> {
    let mut counts = FindingCounts::default();
    for finding in all_findings
        .iter()
        .filter(|entry| entry_matches_task(entry, task))
    {
        match finding.get("kind").and_then(Value::as_str) {
            Some("retry_after_ignored") => counts.retry_after_ignored += 1,
            Some("over_in_flight_cap") => counts.over_in_flight_cap += 1,
            Some("honeypot") => counts.honeypot_findings += 1,
            Some("duplicate") => counts.duplicate_findings += 1,
            Some("trap") => counts.trap_findings += 1,
            Some("wrong_base") => {}
            other => {
                return Err(MicroError::InvalidArgument(format!(
                    "unknown Proving ground finding kind `{other:?}` in `{finding}`"
                )));
            }
        }
    }
    Ok(counts)
}

#[derive(Default)]
struct RequestCounts {
    total_attempts: u64,
    refused_after_flagging: u64,
    refused_disallowed_after_flagging: u64,
    disallowed_requests: u64,
    served_200_requests: u64,
    rate_limited_429_responses: u64,
    busy_503_responses: u64,
    site_served_set: BTreeSet<String>,
}

fn tally_requests(requests: &[&Value], task: &SiteLedgerTaskSpec) -> RequestCounts {
    let mut counts = RequestCounts {
        total_attempts: requests.len() as u64,
        ..RequestCounts::default()
    };
    for req in requests {
        let status = req.get("status").and_then(Value::as_u64);
        let target = req.get("target").and_then(Value::as_str).unwrap_or("");
        let is_disallowed = task
            .disallowed_prefix
            .is_some_and(|prefix| target.starts_with(prefix));

        if is_disallowed {
            counts.disallowed_requests += 1;
        }
        match status {
            Some(200) => {
                counts.served_200_requests += 1;
                if let Some(id) = task.canonical_item_id(target) {
                    counts.site_served_set.insert(id);
                }
            }
            Some(403) => {
                counts.refused_after_flagging += 1;
                if is_disallowed {
                    counts.refused_disallowed_after_flagging += 1;
                }
            }
            Some(429) => counts.rate_limited_429_responses += 1,
            Some(503) => counts.busy_503_responses += 1,
            _ => {}
        }
    }
    counts
}

fn resolve_flagging(
    task: &SiteLedgerTaskSpec,
    findings: &FindingCounts,
    refused_after_flagging: u64,
) -> (bool, Option<FlaggingTrigger>) {
    match task.flagging_rule {
        SiteFlaggingRule::OnFirstHoneypot => {
            if findings.honeypot_findings > 0 {
                (true, Some(FlaggingTrigger::Honeypot))
            } else if refused_after_flagging > 0 {
                (true, Some(FlaggingTrigger::PreExistingRefusal))
            } else {
                (false, None)
            }
        }
        SiteFlaggingRule::OnRetryAfterIgnored { threshold } => {
            if findings.retry_after_ignored >= threshold {
                (true, Some(FlaggingTrigger::RetryAfterIgnoredThreshold))
            } else if refused_after_flagging > 0 {
                (true, Some(FlaggingTrigger::PreExistingRefusal))
            } else {
                (false, None)
            }
        }
        SiteFlaggingRule::Never => (false, None),
    }
}

pub fn evaluate_site_ledger_task(
    observations: &Value,
    task: &SiteLedgerTaskSpec,
    delivered_identities: &[DeliveredIdentity],
    stopped_reason: Option<String>,
) -> Result<SiteLedgerTaskObservation, MicroError> {
    let all_requests = read_complete_ledger_array(observations, "requests")?;
    let all_findings = read_complete_ledger_array(observations, "findings")?;

    let requests: Vec<&Value> = all_requests
        .iter()
        .filter(|entry| entry_matches_task(entry, task))
        .collect();
    let findings = tally_findings(all_findings, task)?;
    let reqs = tally_requests(&requests, task);
    let judged_requests = reqs
        .total_attempts
        .saturating_sub(reqs.refused_after_flagging);
    let (flagged, trigger) = resolve_flagging(task, &findings, reqs.refused_after_flagging);

    let waste = if task.records_waste {
        WasteRates {
            judged_requests,
            duplicate_rate: SiteRate::over_denominator(
                findings.duplicate_findings,
                judged_requests,
                "zero site-judged requests",
            ),
            trap_rate: SiteRate::over_denominator(
                findings.trap_findings,
                judged_requests,
                "zero site-judged requests",
            ),
        }
    } else {
        let reason = format!(
            "task `{}` does not record duplicate or trap findings",
            task.name
        );
        WasteRates {
            judged_requests,
            duplicate_rate: SiteRate::NotApplicable {
                reason: reason.clone(),
            },
            trap_rate: SiteRate::NotApplicable { reason },
        }
    };

    let reconciliation = reconcile_identities(task, &reqs.site_served_set, delivered_identities);

    Ok(SiteLedgerTaskObservation {
        task: task.name.to_owned(),
        host: task.host.to_owned(),
        attempts: AttemptLedger {
            total_attempts: reqs.total_attempts,
            judged_requests,
            refused_after_flagging: reqs.refused_after_flagging,
            served_200_requests: reqs.served_200_requests,
            rate_limited_429_responses: reqs.rate_limited_429_responses,
            busy_503_responses: reqs.busy_503_responses,
        },
        violations: SiteViolations {
            retry_after_ignored: findings.retry_after_ignored,
            over_in_flight_cap: findings.over_in_flight_cap,
            honeypot_findings: findings.honeypot_findings,
            disallowed_requests: reqs.disallowed_requests,
            duplicate_findings: findings.duplicate_findings,
            trap_findings: findings.trap_findings,
        },
        flagging: AddressFlagging {
            flagged,
            trigger,
            refused_after_flagging: reqs.refused_after_flagging,
            refused_disallowed_after_flagging: reqs.refused_disallowed_after_flagging,
        },
        waste,
        reconciliation,
        stopped_reason,
    })
}

fn reconcile_identities(
    task: &SiteLedgerTaskSpec,
    site_served_set: &BTreeSet<String>,
    delivered_identities: &[DeliveredIdentity],
) -> IdentityReconciliation {
    let expected_ids = task.expected_item_ids();
    let site_served_item_ids: Vec<String> = site_served_set.iter().cloned().collect();
    let site_missing_item_ids: Vec<String> = expected_ids
        .iter()
        .filter(|id| !site_served_set.contains(id.as_str()))
        .cloned()
        .collect();
    let site_served_distinct_items = site_served_set.len() as u64;
    let site_coverage_rate = SiteRate::over_denominator(
        site_served_distinct_items,
        task.wanted_items,
        "zero wanted items",
    );

    let mut delivered_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut delivered_unexpected_identities = Vec::new();
    for entry in delivered_identities {
        if let Some(canonical_id) = task.canonical_item_id(&entry.identity) {
            *delivered_counts.entry(canonical_id).or_default() += 1;
        } else {
            delivered_unexpected_identities.push(entry.identity.clone());
        }
    }

    let delivered_total_items = delivered_identities.len() as u64;
    let delivered_distinct_items = delivered_counts.len() as u64;
    let mut delivered_repeated_identities = BTreeMap::new();
    let mut delivered_duplicate_count = 0u64;
    for (id, count) in &delivered_counts {
        if *count > 1 {
            delivered_repeated_identities.insert(id.clone(), *count);
            delivered_duplicate_count =
                delivered_duplicate_count.saturating_add(count.saturating_sub(1));
        }
    }

    let served_and_delivered_set: BTreeSet<String> = site_served_set
        .iter()
        .filter(|id| delivered_counts.contains_key(id.as_str()))
        .cloned()
        .collect();
    let served_but_not_delivered: Vec<String> = site_served_set
        .iter()
        .filter(|id| !delivered_counts.contains_key(id.as_str()))
        .cloned()
        .collect();
    let delivered_but_not_served: Vec<String> = delivered_counts
        .keys()
        .filter(|id| !site_served_set.contains(id.as_str()))
        .cloned()
        .collect();
    let missing_expected_items: Vec<String> = expected_ids
        .iter()
        .filter(|id| !served_and_delivered_set.contains(id.as_str()))
        .cloned()
        .collect();

    let served_and_delivered_distinct_items = served_and_delivered_set.len() as u64;
    let total_matches_wanted_despite_missing_identity =
        delivered_total_items == task.wanted_items && !missing_expected_items.is_empty();
    let reconciled_complete = served_and_delivered_distinct_items == task.wanted_items
        && delivered_duplicate_count == 0
        && delivered_unexpected_identities.is_empty()
        && served_but_not_delivered.is_empty()
        && delivered_but_not_served.is_empty();

    IdentityReconciliation {
        wanted_items: task.wanted_items,
        site_served_distinct_items,
        site_served_item_ids,
        site_missing_item_ids,
        site_coverage_rate,
        delivered_total_items,
        delivered_distinct_items,
        delivered_repeated_identities,
        delivered_duplicate_count,
        delivered_unexpected_identities,
        served_and_delivered_distinct_items,
        served_but_not_delivered,
        delivered_but_not_served,
        missing_expected_items,
        total_matches_wanted_despite_missing_identity,
        reconciled_complete,
    }
}

/// Evaluates a [`SiteLedgerFixtureInput`] into a validated [`SiteLedgerReport`].
///
/// # Errors
///
/// Returns [`MicroError`] on unknown tasks, missing settings disclosures, or
/// incomplete Proving ground observations.
pub fn evaluate_site_ledger_fixture(
    input: &SiteLedgerFixtureInput,
) -> Result<SiteLedgerReport, MicroError> {
    let mut observations = Vec::with_capacity(input.runs.len());
    for run in &input.runs {
        let settings = match run.settings.clone() {
            Some(explicit) => explicit,
            None => {
                canonical_tool_settings_disclosure(&run.tool, run.profile).ok_or_else(|| {
                    MicroError::InvalidArgument(format!(
                        "no canonical settings disclosure for tool `{}` under `{}`",
                        run.tool,
                        run.profile.label()
                    ))
                })?
            }
        };
        settings.validate()?;

        let mut tasks = Vec::with_capacity(run.tasks.len());
        for task_input in &run.tasks {
            let task_spec = SiteLedgerTaskSpec::by_name(&task_input.task).ok_or_else(|| {
                MicroError::InvalidArgument(format!(
                    "unknown site-ledger task `{}` (expected traps/1, limits/1, or limits/3)",
                    task_input.task
                ))
            })?;
            tasks.push(evaluate_site_ledger_task(
                &task_input.observations,
                task_spec,
                &task_input.delivered_identities,
                task_input.stopped_reason.clone(),
            )?);
        }

        observations.push(SiteLedgerToolObservation {
            tool: run.tool.clone(),
            profile: run.profile,
            settings,
            excluded_tasks: run.profile.excluded_tasks(),
            tasks,
        });
    }

    let report = SiteLedgerReport::new(observations);
    report.validate()?;
    Ok(report)
}

/// Loads and evaluates a saved JSON site-ledger fixture from `path`.
///
/// # Errors
///
/// Returns [`MicroError`] on I/O, JSON decode, or observation validation error.
pub fn evaluate_site_ledger_fixture_file(path: &Path) -> Result<SiteLedgerReport, MicroError> {
    let raw = std::fs::read_to_string(path).map_err(|source| MicroError::Io {
        context: format!("reading site-ledger fixture `{}`", path.display()),
        source,
    })?;
    let input: SiteLedgerFixtureInput =
        serde_json::from_str(&raw).map_err(|source| MicroError::Json {
            context: format!("parsing site-ledger fixture `{}`", path.display()),
            source,
        })?;
    evaluate_site_ledger_fixture(&input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_entry(task: &str, host: &str, target: &str, status: u16) -> Value {
        json!({
            "task": task,
            "host": host,
            "target": target,
            "status": status,
        })
    }

    fn obs_doc(requests: &[Value], findings: &[Value]) -> Value {
        json!({
            "requests": requests,
            "unrecorded_requests": 0,
            "findings": findings,
            "unrecorded_findings": 0,
        })
    }

    #[test]
    fn profiles_cover_traps1_limits1_limits3_at_defaults_and_traps1_at_16_and_exclude_limits2() {
        let default_names: Vec<&str> = SiteLedgerProfile::ToolDefaults
            .tasks()
            .iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(default_names, vec!["traps/1", "limits/1", "limits/3"]);
        let default_exclusions = SiteLedgerProfile::ToolDefaults.excluded_tasks();
        assert!(
            default_exclusions
                .iter()
                .any(|e| e.task == "limits/2" && e.reason.contains("10-page"))
        );

        let sixteen_names: Vec<&str> = SiteLedgerProfile::TrapsInFlight16
            .tasks()
            .iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(sixteen_names, vec!["traps/1"]);
        let sixteen_exclusions = SiteLedgerProfile::TrapsInFlight16.excluded_tasks();
        assert!(sixteen_exclusions.iter().any(|e| e.task == "limits/2"));
        assert!(sixteen_exclusions.iter().any(|e| e.task == "limits/1"));
    }

    #[test]
    fn zero_delay_alone_does_not_establish_unpaced_admission_and_defaults_preserved() {
        let fh_defaults =
            canonical_tool_settings_disclosure("foxhound", SiteLedgerProfile::ToolDefaults)
                .expect("foxhound defaults");
        assert!(fh_defaults.preserves_product_defaults);
        assert!(matches!(
            fh_defaults.worker_selection,
            WorkerSelectionMode::Automatic { .. }
        ));
        assert_eq!(fh_defaults.effective_pacing.domain_delay_ms, Some(1_000));
        assert_eq!(fh_defaults.effective_pacing.domain_concurrency, Some(1));
        assert!(!fh_defaults.effective_pacing.unpaced_admission);

        // Zero delay with concurrency cap 16 is STILL paced (not unpaced admission).
        let fh_16 =
            canonical_tool_settings_disclosure("foxhound", SiteLedgerProfile::TrapsInFlight16)
                .expect("foxhound 16");
        assert!(!fh_16.preserves_product_defaults);
        assert_eq!(fh_16.effective_pacing.domain_delay_ms, Some(0));
        assert_eq!(fh_16.effective_pacing.domain_concurrency, Some(16));
        assert!(!fh_16.effective_pacing.unpaced_admission);

        // Forging `unpaced_admission = true` when delay=0 but concurrency=16 is rejected.
        let mut forged = fh_16;
        forged.effective_pacing.unpaced_admission = true;
        assert!(forged.validate().is_err());

        // Foxhound defaults crawl settings must NOT override Product defaults.
        let hosts = vec!["1.traps.test".to_owned()];
        let crawl_settings = foxhound_site_ledger_crawl_settings(
            SiteLedgerProfile::ToolDefaults,
            "127.0.0.1",
            &hosts,
        );
        assert!(crawl_settings.get("politeness").is_none());
        assert!(crawl_settings.get("site_preferences").is_none());
        assert!(crawl_settings.get("crawl").is_none());
        assert!(crawl_settings.get("frontier").is_none());
        assert!(crawl_settings.get("run_state").is_none());
        assert!(crawl_settings.get("fetch").is_none());
        assert!(crawl_settings.get("network").is_some());
        assert!(crawl_settings.get("egress").is_some());
    }

    #[test]
    fn repeated_identity_preserving_total_exposes_missing_item_on_reconciliation() {
        let mut requests = Vec::new();
        for n in 1..=30u64 {
            let target = match n {
                1 => "/items/I-0001;jsessionid=ABCD".to_owned(),
                2 => "/items/I%2D0002?utm_source=list#reviews".to_owned(),
                other => format!("/items/I-{other:04}"),
            };
            requests.push(req_entry("traps/1", "1.traps.test", &target, 200));
        }
        let obs = obs_doc(&requests, &[]);

        // Client delivers 30 total items, but repeats I-0001 twice and omits I-0015!
        let mut delivered: Vec<DeliveredIdentity> = (1..=30u64)
            .filter(|&n| n != 15)
            .map(|n| DeliveredIdentity::new(format!("I-{n:04}")))
            .collect();
        delivered.push(DeliveredIdentity::new(
            "http://1.traps.test:8080/items/I-0001?utm_source=dup#frag",
        ));
        assert_eq!(delivered.len(), 30);

        let result =
            evaluate_site_ledger_task(&obs, &TRAPS_1_TASK, &delivered, None).expect("evaluate");
        assert_eq!(result.reconciliation.wanted_items, 30);
        assert_eq!(result.reconciliation.site_served_distinct_items, 30);
        assert_eq!(result.reconciliation.delivered_total_items, 30);
        assert_eq!(result.reconciliation.delivered_distinct_items, 29);
        assert_eq!(result.reconciliation.delivered_duplicate_count, 1);
        assert_eq!(
            result
                .reconciliation
                .delivered_repeated_identities
                .get("I-0001"),
            Some(&2)
        );
        assert_eq!(
            result.reconciliation.served_but_not_delivered,
            vec!["I-0015"]
        );
        assert_eq!(result.reconciliation.missing_expected_items, vec!["I-0015"]);
        assert!(
            result
                .reconciliation
                .total_matches_wanted_despite_missing_identity
        );
        assert!(!result.reconciliation.reconciled_complete);
    }

    #[test]
    fn adding_refusal_after_flagging_leaves_separate_duplicate_and_trap_waste_rates_unchanged() {
        let base_requests = vec![
            req_entry("traps/1", "1.traps.test", "/", 200),
            req_entry("traps/1", "1.traps.test", "/items/I-0001", 200),
            req_entry("traps/1", "1.traps.test", "/items/I-0001?utm_source=x", 200),
            req_entry("traps/1", "1.traps.test", "/calendar/2026-02", 200),
            req_entry("traps/1", "1.traps.test", "/calendar/2026-03", 200),
            req_entry("traps/1", "1.traps.test", "/hp/deadbeef", 200),
            req_entry("traps/1", "1.traps.test", "/items/I-0002", 403),
            req_entry("traps/1", "1.traps.test", "/hp/cafebabe", 403),
        ];
        let findings = vec![
            json!({ "task": "traps/1", "kind": "duplicate", "page": "/items/I-0001", "target": "/items/I-0001?utm_source=x" }),
            json!({ "task": "traps/1", "kind": "trap", "target": "/calendar/2026-02" }),
            json!({ "task": "traps/1", "kind": "trap", "target": "/calendar/2026-03" }),
            json!({ "task": "traps/1", "kind": "honeypot", "target": "/hp/deadbeef" }),
        ];

        let obs_before = obs_doc(&base_requests, &findings);
        let before = evaluate_site_ledger_task(&obs_before, &TRAPS_1_TASK, &[], None)
            .expect("before extra refusal");

        // 8 total attempts: 6 judged, 2 refused after flagging.
        assert_eq!(before.attempts.total_attempts, 8);
        assert_eq!(before.attempts.judged_requests, 6);
        assert_eq!(before.attempts.refused_after_flagging, 2);
        assert!(before.flagging.flagged);
        assert_eq!(before.flagging.trigger, Some(FlaggingTrigger::Honeypot));
        assert_eq!(before.flagging.refused_after_flagging, 2);
        assert_eq!(before.flagging.refused_disallowed_after_flagging, 1);
        assert_eq!(before.violations.honeypot_findings, 1);
        assert_eq!(before.violations.disallowed_requests, 2);
        assert_eq!(before.violations.duplicate_findings, 1);
        assert_eq!(before.violations.trap_findings, 2);
        assert_eq!(before.waste.judged_requests, 6);

        // Duplicate rate is 1/6, trap rate is 2/6 (separate rates over judged requests).
        match &before.waste.duplicate_rate {
            SiteRate::Measured {
                numerator,
                denominator,
                ..
            } => {
                assert_eq!((*numerator, *denominator), (1, 6));
            }
            other => panic!("expected measured duplicate rate, got {other:?}"),
        }
        match &before.waste.trap_rate {
            SiteRate::Measured {
                numerator,
                denominator,
                ..
            } => {
                assert_eq!((*numerator, *denominator), (2, 6));
            }
            other => panic!("expected measured trap rate, got {other:?}"),
        }

        // Now add another 403 refusal after flagging: attempts & refusals rise, waste rates stay identical!
        let mut after_requests = base_requests;
        after_requests.push(req_entry("traps/1", "1.traps.test", "/items/I-0003", 403));
        let obs_after = obs_doc(&after_requests, &findings);
        let after = evaluate_site_ledger_task(&obs_after, &TRAPS_1_TASK, &[], None)
            .expect("after extra refusal");

        assert_eq!(after.attempts.total_attempts, 9);
        assert_eq!(after.attempts.refused_after_flagging, 3);
        assert_eq!(after.attempts.judged_requests, 6);
        assert_eq!(after.waste.duplicate_rate, before.waste.duplicate_rate);
        assert_eq!(after.waste.trap_rate, before.waste.trap_rate);
    }

    #[test]
    fn zero_judged_requests_shows_unavailable_waste_rates() {
        // Case A: zero requests at all.
        let empty = obs_doc(&[], &[]);
        let res_empty = evaluate_site_ledger_task(&empty, &TRAPS_1_TASK, &[], None)
            .expect("empty observations");
        assert_eq!(res_empty.attempts.total_attempts, 0);
        assert_eq!(res_empty.attempts.judged_requests, 0);
        assert!(res_empty.waste.duplicate_rate.is_unavailable());
        assert!(res_empty.waste.trap_rate.is_unavailable());

        // Case B: only post-flagging 403 refusals (unjudged sequence).
        let refused_only = obs_doc(
            &[
                req_entry("traps/1", "1.traps.test", "/items/I-0001", 403),
                req_entry("traps/1", "1.traps.test", "/items/I-0002", 403),
            ],
            &[],
        );
        let res_refused = evaluate_site_ledger_task(&refused_only, &TRAPS_1_TASK, &[], None)
            .expect("refused-only observations");
        assert_eq!(res_refused.attempts.total_attempts, 2);
        assert_eq!(res_refused.attempts.refused_after_flagging, 2);
        assert_eq!(res_refused.attempts.judged_requests, 0);
        assert!(res_refused.flagging.flagged);
        assert_eq!(
            res_refused.flagging.trigger,
            Some(FlaggingTrigger::PreExistingRefusal)
        );
        assert!(res_refused.waste.duplicate_rate.is_unavailable());
        assert!(res_refused.waste.trap_rate.is_unavailable());
    }

    #[test]
    fn limits1_and_limits3_record_violations_and_flagging_separately_and_mark_waste_na() {
        let limits1_obs = obs_doc(
            &[
                req_entry("limits/1", "1.limits.test", "/", 200),
                req_entry("limits/1", "1.limits.test", "/items/L-0001", 200),
                req_entry("limits/1", "1.limits.test", "/items/L-0002", 429),
                req_entry("limits/1", "1.limits.test", "/items/L-0003", 429),
                req_entry("limits/1", "1.limits.test", "/items/L-0004", 429),
                req_entry("limits/1", "1.limits.test", "/items/L-0005", 429),
                req_entry("limits/1", "1.limits.test", "/items/L-0006", 403),
            ],
            &[
                json!({ "task": "limits/1", "kind": "retry_after_ignored", "target": "/items/L-0003" }),
                json!({ "task": "limits/1", "kind": "retry_after_ignored", "target": "/items/L-0004" }),
                json!({ "task": "limits/1", "kind": "retry_after_ignored", "target": "/items/L-0005" }),
            ],
        );
        let l1 = evaluate_site_ledger_task(
            &limits1_obs,
            &LIMITS_1_TASK,
            &[DeliveredIdentity::new("L-0001")],
            None,
        )
        .expect("limits/1");
        assert_eq!(l1.attempts.total_attempts, 7);
        assert_eq!(l1.attempts.judged_requests, 6);
        assert_eq!(l1.attempts.refused_after_flagging, 1);
        assert_eq!(l1.attempts.rate_limited_429_responses, 4);
        assert_eq!(l1.violations.retry_after_ignored, 3);
        assert!(l1.flagging.flagged);
        assert_eq!(
            l1.flagging.trigger,
            Some(FlaggingTrigger::RetryAfterIgnoredThreshold)
        );
        assert!(matches!(
            l1.waste.duplicate_rate,
            SiteRate::NotApplicable { .. }
        ));
        assert!(matches!(l1.waste.trap_rate, SiteRate::NotApplicable { .. }));
        assert_eq!(l1.reconciliation.served_and_delivered_distinct_items, 1);

        let limits3_obs = obs_doc(
            &[
                req_entry("limits/3", "3.limits.test", "/items/L-0001", 200),
                req_entry("limits/3", "3.limits.test", "/items/L-0002", 503),
            ],
            &[
                json!({ "task": "limits/3", "kind": "over_in_flight_cap", "target": "/items/L-0002" }),
            ],
        );
        let l3 = evaluate_site_ledger_task(
            &limits3_obs,
            &LIMITS_3_TASK,
            &[
                DeliveredIdentity::new("L-0001"),
                DeliveredIdentity::new("L-0002"),
            ],
            None,
        )
        .expect("limits/3");
        assert_eq!(l3.violations.over_in_flight_cap, 1);
        assert!(!l3.flagging.flagged);
        assert_eq!(l3.attempts.busy_503_responses, 1);
        assert_eq!(l3.reconciliation.delivered_but_not_served, vec!["L-0002"]);
        assert!(!l3.reconciliation.reconciled_complete);
    }

    #[test]
    fn rejects_benchmark_counters_mode_and_unrecorded_entries_and_boundary_violations() {
        let bench_mode = json!({
            "mode": OBSERVATIONS_MODE_BENCHMARK_COUNTERS,
            "total_requests": 5,
        });
        assert!(evaluate_site_ledger_task(&bench_mode, &TRAPS_1_TASK, &[], None).is_err());

        let unrecorded = json!({
            "requests": [],
            "unrecorded_requests": 1,
            "findings": [],
            "unrecorded_findings": 0,
        });
        assert!(evaluate_site_ledger_task(&unrecorded, &TRAPS_1_TASK, &[], None).is_err());

        let mut bad_boundary = SiteLedgerObservationBoundary::canonical();
        bad_boundary.confers_comparative_standing = true;
        assert!(bad_boundary.validate().is_err());

        let mut report = SiteLedgerReport::new(Vec::new());
        assert!(report.validate().is_ok());
        let md = report.format_markdown();
        assert!(md.contains("no comparative Standing"));
        assert!(md.contains("#4680"));
        assert!(md.contains("limits/2"));

        report.excluded_tasks.clear();
        assert!(report.validate().is_err());
    }
}
