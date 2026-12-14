//! Versioned structured compute Price table loader and validator
//! (ADR 0025, Spec #4667, ticket #4674).
//!
//! Replaces hardcoded compute figures during publication with a versioned,
//! auditable `price-table.toml` manifest. Missing required unit prices stay
//! `None` so cost views emit `"unknown"` and dependent cost/Pareto ranks stay
//! unavailable rather than coercing missing prices to `$0.00`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{IsoDate, PublishError};
use crate::views::ComputeRateCard;

/// Current schema version for `goodfetch-bench/price-table.toml`.
pub const PRICE_TABLE_SCHEMA_VERSION: u32 = 1;

/// Default relative path of the committed compute Price table inside a repository.
pub const DEFAULT_PRICE_TABLE_REL_PATH: &str = "goodfetch-bench/price-table.toml";

/// Embedded default `price-table.toml` compiled into `goodfetch-bench`.
const BUILTIN_PRICE_TABLE_TOML: &str = include_str!("../../price-table.toml");

/// Unit prices in the versioned compute Price table.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeUnitPrices {
    /// Dedicated host hourly rental rate in USD (View 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_host_usd_per_hour: Option<f64>,
    /// Normalized vCPU unit price in USD per `CPU·s` (View 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_cpu_second: Option<f64>,
    /// Normalized memory unit price in USD per `RAM·GB·s` (View 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_ram_gb_second: Option<f64>,
}

/// Versioned structured compute Price table manifest (`price-table.toml`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputePriceTable {
    /// Manifest schema version (must equal [`PRICE_TABLE_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Versioned Price table identifier (for example `goodfetch-price-table.v1`).
    pub version: String,
    /// Effective ISO-8601 calendar date (`YYYY-MM-DD`).
    pub effective_date: String,
    /// Currency code (for example `USD`).
    pub currency: String,
    /// Public source reference for the unit rates.
    pub source: String,
    /// Unit prices for dedicated host rental and normalized compute density.
    pub compute: ComputeUnitPrices,
}

impl ComputePriceTable {
    /// Parses and validates a compute Price table from TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::InvalidRunData`] when TOML parsing fails or any
    /// schema, date, currency, or numeric invariant is violated.
    pub fn parse_toml(raw: &str, origin: &str) -> Result<Self, PublishError> {
        let parsed: Self = toml::from_str(raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing compute Price table `{origin}`: {err}"),
        })?;
        parsed.validate(origin)?;
        Ok(parsed)
    }

    /// Validates schema version, metadata fields, effective date, and finite
    /// non-negative prices (leaving omitted `None` prices allowed so missing
    /// required prices yield `"unknown"` and unavailable ranks).
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::InvalidRunData`] on any invalid field.
    pub fn validate(&self, origin: &str) -> Result<(), PublishError> {
        if self.schema_version != PRICE_TABLE_SCHEMA_VERSION {
            return Err(PublishError::InvalidRunData {
                reason: format!(
                    "compute Price table `{origin}` has unsupported schema_version={} (expected {PRICE_TABLE_SCHEMA_VERSION})",
                    self.schema_version
                ),
            });
        }
        if self.version.trim().is_empty() {
            return Err(PublishError::InvalidRunData {
                reason: format!("compute Price table `{origin}` has empty `version`"),
            });
        }
        IsoDate::parse(&self.effective_date).map_err(|_| PublishError::InvalidRunData {
            reason: format!(
                "compute Price table `{origin}` has invalid `effective_date` `{}` (expected YYYY-MM-DD)",
                self.effective_date
            ),
        })?;
        if self.currency.trim().is_empty() {
            return Err(PublishError::InvalidRunData {
                reason: format!("compute Price table `{origin}` has empty `currency`"),
            });
        }
        if self.source.trim().is_empty() {
            return Err(PublishError::InvalidRunData {
                reason: format!("compute Price table `{origin}` has empty `source`"),
            });
        }
        for (name, value) in [
            (
                "compute.dedicated_host_usd_per_hour",
                self.compute.dedicated_host_usd_per_hour,
            ),
            (
                "compute.usd_per_cpu_second",
                self.compute.usd_per_cpu_second,
            ),
            (
                "compute.usd_per_ram_gb_second",
                self.compute.usd_per_ram_gb_second,
            ),
        ] {
            if let Some(v) = value
                && (!v.is_finite() || v < 0.0)
            {
                return Err(PublishError::InvalidRunData {
                    reason: format!(
                        "compute Price table `{origin}` has invalid `{name}`={v} (expected finite non-negative number)"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Returns `true` when both normalized compute-density unit prices
    /// (`usd_per_cpu_second` and `usd_per_ram_gb_second`) are present.
    #[must_use]
    pub const fn has_compute_density_prices(&self) -> bool {
        self.compute.usd_per_cpu_second.is_some() && self.compute.usd_per_ram_gb_second.is_some()
    }

    /// Converts this versioned Price table into the harness [`ComputeRateCard`]
    /// consumed by `views::build_views` and `stats::compare_campaign_claims`.
    #[must_use]
    pub fn to_rate_card(&self) -> ComputeRateCard {
        ComputeRateCard {
            version: self.version.clone(),
            effective_date: self.effective_date.clone(),
            source: self.source.clone(),
            dedicated_host_usd_per_hour: self.compute.dedicated_host_usd_per_hour,
            usd_per_cpu_second: self.compute.usd_per_cpu_second,
            usd_per_ram_gb_second: self.compute.usd_per_ram_gb_second,
        }
    }

    /// Wraps an existing [`ComputeRateCard`] into a [`ComputePriceTable`] snapshot.
    #[must_use]
    pub fn from_rate_card(card: &ComputeRateCard) -> Self {
        Self {
            schema_version: PRICE_TABLE_SCHEMA_VERSION,
            version: card.version.clone(),
            effective_date: card.effective_date.clone(),
            currency: "USD".to_owned(),
            source: card.source.clone(),
            compute: ComputeUnitPrices {
                dedicated_host_usd_per_hour: card.dedicated_host_usd_per_hour,
                usd_per_cpu_second: card.usd_per_cpu_second,
                usd_per_ram_gb_second: card.usd_per_ram_gb_second,
            },
        }
    }
}

/// Loads and validates the embedded versioned compute Price table
/// (`goodfetch-bench/price-table.toml`).
///
/// # Errors
///
/// Returns [`PublishError::InvalidRunData`] if the embedded TOML is invalid.
pub fn load_builtin_price_table() -> Result<ComputePriceTable, PublishError> {
    ComputePriceTable::parse_toml(BUILTIN_PRICE_TABLE_TOML, DEFAULT_PRICE_TABLE_REL_PATH)
}

/// Loads and validates a versioned compute Price table from `path`.
///
/// # Errors
///
/// Returns [`PublishError::Io`] on unreadable files or [`PublishError::InvalidRunData`]
/// on malformed or invalid TOML contents.
pub fn load_price_table_from_path(path: &Path) -> Result<ComputePriceTable, PublishError> {
    let raw = std::fs::read_to_string(path).map_err(|source| PublishError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    ComputePriceTable::parse_toml(&raw, &path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use crate::trial_schema::{
        InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    };
    use crate::types::{CpuUsage, MemorySample, Metric, NetworkLatencyProfile, ProcessTreeUsage};
    use crate::views::{CostValue, build_views};

    #[expect(
        clippy::too_many_arguments,
        reason = "test trial factory parameterizes attempt outcome and resource consumption cleanly"
    )]
    fn synthetic_attempt(
        block: u32,
        verified_results: u64,
        same_work_ok: bool,
        timed_out: bool,
        failed_reason: Option<&str>,
        window_ms: f64,
        cpu_s: f64,
        ram_gb_s: f64,
    ) -> Layer3TrialRecord {
        Layer3TrialRecord {
            schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "price-test".to_owned(),
                product_version: "0.2.0".to_owned(),
                commit: "111111111111".to_owned(),
                run_id: "run-1".to_owned(),
                host_id: "sha256:host".to_owned(),
                workload_digest: "sha256:workload".to_owned(),
                workload_size: Some(2),
                allocator: Some("mimalloc".to_owned()),
                settings_profile: None,
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                block,
                task: "task-0".to_owned(),
                arm: "foxhound".to_owned(),
                attempt_id: format!("attempt-b{block}"),
            },
            family: "raw".to_owned(),
            product: "foxhound".to_owned(),
            lifecycle: LifecycleKind::Warm,
            network_profile: NetworkLatencyProfile::None,
            window_ms,
            wall_ms: window_ms,
            verified_results,
            false_success_count: 0,
            same_work_ok,
            oracle_ok: same_work_ok,
            timed_out,
            failed_reason: failed_reason.map(str::to_owned),
            usage: ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: cpu_s,
                    system_seconds: 0.0,
                }),
                peak_memory_bytes: Metric::Measured(64 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(ram_gb_s),
                memory_samples: 4,
                memory_sample: MemorySample {
                    sum_pss_bytes: Metric::Measured(64 * 1024 * 1024),
                    ..MemorySample::not_applicable()
                },
                processes_observed: 1,
                wall_seconds: window_ms / 1000.0,
            },
            client_usage: None,
            external_service_charge_usd: None,
            surviving_children: 0,
            open_loop: None,
            latency_histogram: None,
            invalidation: InvalidationState::Valid,
            archived: false,
            archived_at_utc: None,
            redo_generation: 0,
            redo_seed: None,
            redo_reason: None,
            extraction_f1: None,
            extraction_rouge_lsum: None,
            collie_actions: None,
            delivery_timing: None,
            witness_eligibility: crate::types::WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: None,
            provenance: None,
            antibot_w8: None,
        }
    }

    #[test]
    fn builtin_price_table_loads_and_validates() {
        let table = load_builtin_price_table().expect("builtin price-table.toml must parse");
        assert_eq!(table.schema_version, PRICE_TABLE_SCHEMA_VERSION);
        assert_eq!(table.version, "goodfetch-price-table.v1");
        assert_eq!(table.currency, "USD");
        assert!(table.has_compute_density_prices());
        assert_eq!(table.compute.dedicated_host_usd_per_hour, Some(1.10));
        assert_eq!(table.compute.usd_per_cpu_second, Some(0.000_011_5));
        assert_eq!(table.compute.usd_per_ram_gb_second, Some(0.000_001_3));
    }

    #[test]
    fn price_table_rejects_negative_and_malformed_entries() {
        let bad_negative = r#"
schema_version = 1
version = "bad.v1"
effective_date = "2026-12-13"
currency = "USD"
source = "test"
[compute]
usd_per_cpu_second = -0.01
"#;
        assert!(ComputePriceTable::parse_toml(bad_negative, "test").is_err());

        let bad_date = r#"
schema_version = 1
version = "bad.v1"
effective_date = "not-a-date"
currency = "USD"
source = "test"
[compute]
usd_per_cpu_second = 0.01
"#;
        assert!(ComputePriceTable::parse_toml(bad_date, "test").is_err());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies exact scaled cost deltas for failed + timed-out attempts, zero verified deliveries, and missing required prices together"
    )]
    fn adding_failed_and_timed_out_attempts_increases_cost_per_1k_by_exact_scaled_resource_use() {
        let toml_text = r#"
schema_version = 1
version = "test-price-table.v1"
effective_date = "2026-12-13"
currency = "USD"
source = "test fixture"
[compute]
dedicated_host_usd_per_hour = 3.60
usd_per_cpu_second = 0.001
usd_per_ram_gb_second = 0.0005
"#;
        let table = ComputePriceTable::parse_toml(toml_text, "fixture").expect("parse table");
        let rate_card = table.to_rate_card();

        // Keep two verified results fixed (1 verified in block 0, 1 verified in block 1).
        let base_trials = vec![
            synthetic_attempt(0, 1, true, false, None, 1_000.0, 2.0, 4.0),
            synthetic_attempt(1, 1, true, false, None, 1_000.0, 2.0, 4.0),
        ];
        let base_views = build_views(&base_trials, &rate_card).expect("base views");
        assert_eq!(base_views.len(), 1);
        let base_compute = base_views[0]
            .view4_compute_density
            .usd_per_1k_verified
            .as_usd()
            .expect("base compute cost");
        let base_host = base_views[0]
            .view3_dedicated_host
            .usd_per_1k_verified
            .as_usd()
            .expect("base host cost");
        assert_eq!(base_views[0].view1_raw.verified_results, 2);

        // Add one failed attempt and one timed-out attempt with known positive resource use.
        let mut with_failures = base_trials;
        with_failures.push(synthetic_attempt(
            2,
            0,
            false,
            false,
            Some("adapter_error"),
            2_000.0,
            3.0,
            6.0,
        ));
        with_failures.push(synthetic_attempt(
            3,
            0,
            false,
            true,
            Some("timeout"),
            5_000.0,
            4.0,
            8.0,
        ));
        let fail_views = build_views(&with_failures, &rate_card).expect("fail views");
        assert_eq!(fail_views[0].view1_raw.verified_results, 2);
        let fail_compute = fail_views[0]
            .view4_compute_density
            .usd_per_1k_verified
            .as_usd()
            .expect("fail compute cost");
        let fail_host = fail_views[0]
            .view3_dedicated_host
            .usd_per_1k_verified
            .as_usd()
            .expect("fail host cost");

        // Exact delta: extra (cpu = 3 + 4 = 7 s, ram = 6 + 8 = 14 GB*s) divided by 2 verified * 1000.
        let expected_compute_delta = ((7.0 * 0.001) + (14.0 * 0.0005)) * (1_000.0 / 2.0);
        assert!(
            ((fail_compute - base_compute) - expected_compute_delta).abs() < 1e-12,
            "compute delta {} != expected {expected_compute_delta}",
            fail_compute - base_compute
        );

        // Exact host delta: extra 7.0 s / 3600 * $3.60/h = $0.007 divided by 2 verified * 1000 = $3.50.
        let expected_host_delta = ((7.0 / 3600.0) * 3.60) * (1_000.0 / 2.0);
        assert!(
            ((fail_host - base_host) - expected_host_delta).abs() < 1e-12,
            "host delta {} != expected {expected_host_delta}",
            fail_host - base_host
        );

        // Zero verified delivery -> CostValue::Unknown.
        let zero_verified = vec![synthetic_attempt(
            0,
            0,
            false,
            true,
            Some("timeout"),
            1_000.0,
            2.0,
            4.0,
        )];
        let zero_views = build_views(&zero_verified, &rate_card).expect("zero views");
        assert_eq!(
            zero_views[0].view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            zero_views[0].view3_dedicated_host.usd_per_1k_verified,
            CostValue::unknown()
        );

        // Missing required price -> CostValue::Unknown.
        let missing_cpu_toml = r#"
schema_version = 1
version = "partial-price-table.v1"
effective_date = "2026-12-13"
currency = "USD"
source = "test fixture"
[compute]
dedicated_host_usd_per_hour = 3.60
usd_per_ram_gb_second = 0.0005
"#;
        let partial_table =
            ComputePriceTable::parse_toml(missing_cpu_toml, "partial").expect("parse partial");
        let partial_views =
            build_views(&with_failures, &partial_table.to_rate_card()).expect("partial views");
        assert_eq!(
            partial_views[0].view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        assert!(
            partial_views[0]
                .view3_dedicated_host
                .usd_per_1k_verified
                .as_usd()
                .is_some()
        );
    }
}
