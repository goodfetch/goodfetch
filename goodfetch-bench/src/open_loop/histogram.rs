//! Exact pure-Rust High Dynamic Range Histogram (`HdrHistogram`) with lossless
//! multi-trial merging and statistical-modesty quantile reporting (spec #4143,
//! ticket #4169).
//!
//! Uses logarithmic bucketing with configurable significant digits (1..=5,
//! default 3 for <= 0.1% relative error across the full dynamic range) so
//! multi-trial distributions are aggregated exclusively by merging histograms,
//! never by averaging percentiles.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::schema::MicroError;

/// Minimum sample count required before reporting `p95` (NIST floor: `ceil(ln(0.05)/ln(0.95)) = 59`).
pub const MIN_SAMPLES_FOR_P95: u64 = 59;

/// Minimum sample count required before reporting `p99` (NIST floor: `ceil(ln(0.05)/ln(0.99)) = 299`).
pub const MIN_SAMPLES_FOR_P99: u64 = 299;

/// Minimum sample count required before reporting `p99.9` (NIST floor: `ceil(ln(0.05)/ln(0.999)) = 2,995`).
pub const MIN_SAMPLES_FOR_P999: u64 = 2_995;

/// Default lowest discernible value (1 nanosecond).
pub const DEFAULT_LOWEST_NS: u64 = 1;

/// Default highest trackable value (60 seconds in nanoseconds).
pub const DEFAULT_HIGHEST_NS: u64 = 60_000_000_000;

/// Default significant value digits (3 decimal digits -> <= 0.1% precision).
pub const DEFAULT_SIGFIGS: u8 = 3;

/// Exact High Dynamic Range Histogram supporting O(1) recording and lossless
/// associative merging across trials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HdrHistogram {
    lowest_discernible_value: u64,
    highest_trackable_value: u64,
    significant_digits: u8,
    unit_magnitude: u32,
    sub_bucket_half_count_magnitude: u32,
    sub_bucket_half_count: usize,
    sub_bucket_count: usize,
    sub_bucket_mask: u64,
    counts: Vec<u64>,
    total_count: u64,
    min_value: u64,
    max_value: u64,
    clamped_count: u64,
}

impl HdrHistogram {
    /// Creates a new `HdrHistogram` covering `[lowest_discernible_value, highest_trackable_value]`
    /// with `significant_digits` decimal digits of precision (`1..=5`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if bounds or `significant_digits` are invalid.
    pub fn new(
        lowest_discernible_value: u64,
        highest_trackable_value: u64,
        significant_digits: u8,
    ) -> Result<Self, MicroError> {
        if lowest_discernible_value == 0 {
            return Err(MicroError::InvalidArgument(
                "HdrHistogram lowest_discernible_value must be >= 1".to_owned(),
            ));
        }
        if highest_trackable_value < lowest_discernible_value.saturating_mul(2) {
            return Err(MicroError::InvalidArgument(format!(
                "HdrHistogram highest_trackable_value ({highest_trackable_value}) must be >= 2 * lowest ({lowest_discernible_value})"
            )));
        }
        if !(1..=5).contains(&significant_digits) {
            return Err(MicroError::InvalidArgument(format!(
                "HdrHistogram significant_digits must be in 1..=5, got {significant_digits}"
            )));
        }

        let unit_magnitude = lowest_discernible_value.ilog2();
        let largest_single_unit = 2u64.saturating_mul(10u64.pow(u32::from(significant_digits)));
        let sub_bucket_count_magnitude = ceil_log2(largest_single_unit).max(1);
        let sub_bucket_half_count_magnitude = sub_bucket_count_magnitude - 1;
        let sub_bucket_count = 1usize << sub_bucket_count_magnitude;
        let sub_bucket_half_count = sub_bucket_count >> 1;
        let sub_bucket_mask = ((sub_bucket_count as u64) - 1) << unit_magnitude;

        let max_bucket = bucket_index_raw(
            highest_trackable_value,
            sub_bucket_mask,
            sub_bucket_count_magnitude,
            unit_magnitude,
        );
        let counts_len = (max_bucket + 2)
            .checked_mul(sub_bucket_half_count)
            .ok_or_else(|| {
                MicroError::InvalidArgument("HdrHistogram bucket array overflow".to_owned())
            })?;

        Ok(Self {
            lowest_discernible_value,
            highest_trackable_value,
            significant_digits,
            unit_magnitude,
            sub_bucket_half_count_magnitude,
            sub_bucket_half_count,
            sub_bucket_count,
            sub_bucket_mask,
            counts: vec![0u64; counts_len],
            total_count: 0,
            min_value: u64::MAX,
            max_value: 0,
            clamped_count: 0,
        })
    }

    /// Creates a standard nanosecond latency histogram (`1 ns ..= 60 s`, 3 sigfigs).
    ///
    /// # Panics
    ///
    /// Never: default constants are valid by construction.
    #[must_use]
    pub fn default_nanos() -> Self {
        Self::new(DEFAULT_LOWEST_NS, DEFAULT_HIGHEST_NS, DEFAULT_SIGFIGS)
            .expect("invariant: default nanosecond HdrHistogram parameters are valid")
    }

    /// Records a single sample value. Values above `highest_trackable_value`
    /// are clamped to `highest_trackable_value` and counted in `clamped_count`.
    pub fn record(&mut self, value: u64) {
        self.record_n(value, 1);
    }

    /// Records `count` occurrences of `value`.
    pub fn record_n(&mut self, value: u64, count: u64) {
        if count == 0 {
            return;
        }
        let effective = if value > self.highest_trackable_value {
            self.clamped_count = self.clamped_count.saturating_add(count);
            self.highest_trackable_value
        } else {
            value
        };
        let idx = self.counts_index(effective);
        self.counts[idx] = self.counts[idx].saturating_add(count);
        self.total_count = self.total_count.saturating_add(count);
        self.min_value = self.min_value.min(effective);
        self.max_value = self.max_value.max(effective);
    }

    /// Merges `other` into `self` losslessly by summing every bucket count.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if `self` and `other` have
    /// different bucket geometries (`lowest`, `highest`, or `significant_digits`).
    pub fn merge(&mut self, other: &Self) -> Result<(), MicroError> {
        if self.lowest_discernible_value != other.lowest_discernible_value
            || self.highest_trackable_value != other.highest_trackable_value
            || self.significant_digits != other.significant_digits
            || self.counts.len() != other.counts.len()
        {
            return Err(MicroError::InvalidArgument(format!(
                "cannot merge HdrHistograms with different geometries: ({}, {}, {}) vs ({}, {}, {})",
                self.lowest_discernible_value,
                self.highest_trackable_value,
                self.significant_digits,
                other.lowest_discernible_value,
                other.highest_trackable_value,
                other.significant_digits,
            )));
        }
        if other.total_count == 0 {
            return Ok(());
        }
        for (dst, src) in self.counts.iter_mut().zip(&other.counts) {
            *dst = dst.saturating_add(*src);
        }
        self.total_count = self.total_count.saturating_add(other.total_count);
        self.clamped_count = self.clamped_count.saturating_add(other.clamped_count);
        self.min_value = self.min_value.min(other.min_value);
        self.max_value = self.max_value.max(other.max_value);
        Ok(())
    }

    /// Total number of recorded samples.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.total_count
    }

    /// Whether zero samples have been recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total_count == 0
    }

    /// Number of samples clamped to `highest_trackable_value`.
    #[must_use]
    pub const fn clamped_count(&self) -> u64 {
        self.clamped_count
    }

    /// Minimum recorded sample value, or `None` when empty.
    #[must_use]
    pub const fn min(&self) -> Option<u64> {
        if self.total_count == 0 {
            None
        } else {
            Some(self.min_value)
        }
    }

    /// Maximum recorded sample value, or `None` when empty.
    #[must_use]
    pub const fn max(&self) -> Option<u64> {
        if self.total_count == 0 {
            None
        } else {
            Some(self.max_value)
        }
    }

    /// Arithmetic mean estimated from bucket midpoints, or `None` when empty.
    #[expect(
        clippy::cast_precision_loss,
        reason = "histogram mean is a summary floating-point statistic"
    )]
    #[must_use]
    pub fn mean(&self) -> Option<f64> {
        if self.total_count == 0 {
            return None;
        }
        let mut weighted_sum = 0.0f64;
        for (idx, &count) in self.counts.iter().enumerate() {
            if count == 0 {
                continue;
            }
            let low = self.value_from_index(idx);
            let high = self.highest_equivalent_value(low);
            let mid = f64::midpoint(low as f64, high as f64);
            weighted_sum += mid * (count as f64);
        }
        Some(weighted_sum / (self.total_count as f64))
    }

    /// Returns the value at quantile `q` in `[0.0, 1.0]`, or `None` when empty.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "quantile rank calculation clamps to [1, total_count]"
    )]
    #[must_use]
    pub fn value_at_quantile(&self, q: f64) -> Option<u64> {
        if self.total_count == 0 {
            return None;
        }
        let clamped_q = q.clamp(0.0, 1.0);
        let target_rank =
            ((clamped_q * (self.total_count as f64)).ceil() as u64).clamp(1, self.total_count);
        let mut running = 0u64;
        for (idx, &count) in self.counts.iter().enumerate() {
            if count == 0 {
                continue;
            }
            running = running.saturating_add(count);
            if running >= target_rank {
                let low = self.value_from_index(idx);
                return Some(
                    self.highest_equivalent_value(low)
                        .min(self.highest_trackable_value),
                );
            }
        }
        Some(self.max_value)
    }

    /// Returns the value at percentile `p` in `[0.0, 100.0]`, or `None` when empty.
    #[must_use]
    pub fn value_at_percentile(&self, p: f64) -> Option<u64> {
        self.value_at_quantile(p / 100.0)
    }

    /// Serializes this histogram into a compact sparse bucket snapshot that can
    /// be persisted in JSON artifacts and losslessly merged later.
    #[must_use]
    pub fn to_snapshot(&self) -> HdrHistogramSnapshot {
        let nonzero_buckets = self
            .counts
            .iter()
            .enumerate()
            .filter_map(|(idx, &count)| (count > 0).then_some((idx, count)))
            .collect();
        HdrHistogramSnapshot {
            lowest_discernible_value: self.lowest_discernible_value,
            highest_trackable_value: self.highest_trackable_value,
            significant_digits: self.significant_digits,
            total_count: self.total_count,
            min_value: self.min(),
            max_value: self.max(),
            clamped_count: self.clamped_count,
            nonzero_buckets,
        }
    }

    /// Reconstructs an exact [`HdrHistogram`] from a serialized [`HdrHistogramSnapshot`].
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if the snapshot geometry or
    /// bucket indices/counts are inconsistent.
    pub fn from_snapshot(snapshot: &HdrHistogramSnapshot) -> Result<Self, MicroError> {
        let mut hist = Self::new(
            snapshot.lowest_discernible_value,
            snapshot.highest_trackable_value,
            snapshot.significant_digits,
        )?;
        let counts_len = hist.counts.len();
        let mut summed = 0u64;
        for &(idx, count) in &snapshot.nonzero_buckets {
            let slot = hist.counts.get_mut(idx).ok_or_else(|| {
                MicroError::InvalidArgument(format!(
                    "HdrHistogramSnapshot bucket index {idx} out of bounds (len={counts_len})",
                ))
            })?;
            *slot = slot.saturating_add(count);
            summed = summed.saturating_add(count);
        }
        if summed != snapshot.total_count {
            return Err(MicroError::InvalidArgument(format!(
                "HdrHistogramSnapshot total_count ({}) disagrees with summed bucket counts ({summed})",
                snapshot.total_count
            )));
        }
        hist.total_count = snapshot.total_count;
        hist.clamped_count = snapshot.clamped_count;
        hist.min_value = snapshot.min_value.unwrap_or(u64::MAX);
        hist.max_value = snapshot.max_value.unwrap_or(0);
        Ok(hist)
    }

    fn counts_index(&self, value: u64) -> usize {
        let bucket = bucket_index_raw(
            value,
            self.sub_bucket_mask,
            self.sub_bucket_half_count_magnitude + 1,
            self.unit_magnitude,
        );
        let shift = u32::try_from(bucket)
            .unwrap_or(63)
            .saturating_add(self.unit_magnitude);
        let sub_bucket = usize::try_from(value.checked_shr(shift).unwrap_or(0)).unwrap_or(0);
        let base = if bucket == 0 {
            0
        } else {
            (bucket + 1) * self.sub_bucket_half_count
        };
        let offset = if bucket == 0 {
            sub_bucket
        } else {
            sub_bucket.saturating_sub(self.sub_bucket_half_count)
        };
        (base + offset).min(self.counts.len() - 1)
    }

    fn value_from_index(&self, index: usize) -> u64 {
        let (bucket, sub_bucket) = if index < self.sub_bucket_count {
            (0usize, index)
        } else {
            let bucket = (index >> self.sub_bucket_half_count_magnitude).saturating_sub(1);
            let sub_bucket =
                (index & (self.sub_bucket_half_count - 1)) + self.sub_bucket_half_count;
            (bucket, sub_bucket)
        };
        let shift = u32::try_from(bucket)
            .unwrap_or(63)
            .saturating_add(self.unit_magnitude);
        (sub_bucket as u64).checked_shl(shift).unwrap_or(u64::MAX)
    }

    fn highest_equivalent_value(&self, value: u64) -> u64 {
        let bucket = bucket_index_raw(
            value,
            self.sub_bucket_mask,
            self.sub_bucket_half_count_magnitude + 1,
            self.unit_magnitude,
        );
        let shift = u32::try_from(bucket)
            .unwrap_or(63)
            .saturating_add(self.unit_magnitude);
        let step = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        let base = value & !(step.saturating_sub(1));
        base.saturating_add(step.saturating_sub(1))
    }
}

fn ceil_log2(value: u64) -> u32 {
    if value <= 1 {
        0
    } else {
        64 - (value - 1).leading_zeros()
    }
}

fn bucket_index_raw(
    value: u64,
    sub_bucket_mask: u64,
    sub_bucket_count_magnitude: u32,
    unit_magnitude: u32,
) -> usize {
    let pow2_ceiling = 64 - (value | sub_bucket_mask).leading_zeros();
    let raw = pow2_ceiling.saturating_sub(sub_bucket_count_magnitude + unit_magnitude);
    usize::try_from(raw).unwrap_or(0)
}

/// Sparse lossless JSON representation of an [`HdrHistogram`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HdrHistogramSnapshot {
    /// Lowest discernible value in histogram units.
    pub lowest_discernible_value: u64,
    /// Highest trackable value in histogram units.
    pub highest_trackable_value: u64,
    /// Decimal significant digits (`1..=5`).
    pub significant_digits: u8,
    /// Total number of recorded samples.
    pub total_count: u64,
    /// Minimum recorded value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_value: Option<u64>,
    /// Maximum recorded value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<u64>,
    /// Count of samples clamped at `highest_trackable_value`.
    #[serde(default)]
    pub clamped_count: u64,
    /// Non-zero `(bucket_index, count)` pairs.
    pub nonzero_buckets: Vec<(usize, u64)>,
}

/// Typed reason why a quantile metric could not be reported (#4692).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum QuantileMissingReason {
    /// Zero completed samples were recorded.
    NoSamplesCollected,
    /// Completed sample count fell below the required NIST floor for this quantile.
    BelowFloor {
        /// Completed sample count observed in the histogram.
        observed: u64,
        /// Minimum NIST sample count required for this quantile.
        required: u64,
    },
}

/// Typed quantile measurement distinguishing a measured value from a typed
/// missing state (never fabricating or silently coercing below-floor tails).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub enum QuantileMetric {
    /// Quantile met its NIST sample floor and was measured from the histogram.
    Measured(u64),
    /// Quantile could not be reported (for example `BelowFloor` or `NoSamplesCollected`).
    Missing(QuantileMissingReason),
}

impl QuantileMetric {
    /// Returns `true` when this quantile was measured.
    #[must_use]
    pub const fn is_measured(self) -> bool {
        matches!(self, Self::Measured(_))
    }

    /// Returns the measured nanosecond value when present.
    #[must_use]
    pub const fn measured_value(self) -> Option<u64> {
        match self {
            Self::Measured(ns) => Some(ns),
            Self::Missing(_) => None,
        }
    }

    /// Returns `true` when this quantile is missing because the sample count fell below floor.
    #[must_use]
    pub const fn is_below_floor(self) -> bool {
        matches!(
            self,
            Self::Missing(QuantileMissingReason::BelowFloor { .. })
        )
    }
}

/// Statistically modest quantile summary extracted from a merged [`HdrHistogram`].
///
/// Enforces NIST sample-size floors (#4692):
/// - `p95` emits [`QuantileMetric::Missing`] (`BelowFloor`) whenever `sample_count < 59`
/// - `p99` emits [`QuantileMetric::Missing`] (`BelowFloor`) whenever `sample_count < 299`
/// - `p99.9` emits [`QuantileMetric::Missing`] (`BelowFloor`) whenever `sample_count < 2,995`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuantileSummary {
    /// Total sample count `N` from the merged `HdrHistogram`.
    pub sample_count: u64,
    /// Minimum observed value in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ns: Option<u64>,
    /// Mean observed value in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_ns: Option<f64>,
    /// Median (`p50`) in nanoseconds (`N >= 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ns: Option<u64>,
    /// 95th percentile in nanoseconds (strictly `None` when `N < 59`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ns: Option<u64>,
    /// 99th percentile in nanoseconds (strictly `None` when `N < 299`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ns: Option<u64>,
    /// 99.9th percentile in nanoseconds (strictly `None` when `N < 2,995`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p999_ns: Option<u64>,
    /// Typed `p50` metric (`Measured(ns)` or `Missing(NoSamplesCollected)`).
    pub p50_metric: QuantileMetric,
    /// Typed `p95` metric (`Measured(ns)` when `N >= 59`, `Missing(BelowFloor)` otherwise).
    pub p95_metric: QuantileMetric,
    /// Typed `p99` metric (`Measured(ns)` when `N >= 299`, `Missing(BelowFloor)` otherwise).
    pub p99_metric: QuantileMetric,
    /// Typed `p99.9` metric (`Measured(ns)` when `N >= 2,995`, `Missing(BelowFloor)` otherwise).
    pub p999_metric: QuantileMetric,
    /// Maximum observed value in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ns: Option<u64>,
    /// Human-readable modesty explanation when `p95` is suppressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_suppressed: Option<String>,
    /// Human-readable modesty explanation when `p99` is suppressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_suppressed: Option<String>,
    /// Human-readable modesty explanation when `p99.9` is suppressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p999_suppressed: Option<String>,
}

fn evaluate_floored_quantile(
    histogram: &HdrHistogram,
    percentile: f64,
    floor: u64,
) -> (Option<u64>, QuantileMetric, Option<String>) {
    let n = histogram.len();
    if n >= floor
        && let Some(ns) = histogram.value_at_percentile(percentile)
    {
        return (Some(ns), QuantileMetric::Measured(ns), None);
    }
    (
        None,
        QuantileMetric::Missing(QuantileMissingReason::BelowFloor {
            observed: n,
            required: floor,
        }),
        Some(format!("suppressed: below_floor (N={n} < {floor})")),
    )
}

impl QuantileSummary {
    /// Derives a NIST-floor-enforced [`QuantileSummary`] from `histogram`.
    #[must_use]
    pub fn from_histogram(histogram: &HdrHistogram) -> Self {
        let n = histogram.len();
        let p50_ns = histogram.value_at_percentile(50.0);
        let p50_metric = p50_ns.map_or(
            QuantileMetric::Missing(QuantileMissingReason::NoSamplesCollected),
            QuantileMetric::Measured,
        );

        let (p95_ns, p95_metric, p95_suppressed) =
            evaluate_floored_quantile(histogram, 95.0, MIN_SAMPLES_FOR_P95);
        let (p99_ns, p99_metric, p99_suppressed) =
            evaluate_floored_quantile(histogram, 99.0, MIN_SAMPLES_FOR_P99);
        let (tail_999_ns, tail_999_metric, tail_999_suppressed) =
            evaluate_floored_quantile(histogram, 99.9, MIN_SAMPLES_FOR_P999);

        Self {
            sample_count: n,
            min_ns: histogram.min(),
            mean_ns: histogram.mean(),
            p50_ns,
            p95_ns,
            p99_ns,
            p999_ns: tail_999_ns,
            p50_metric,
            p95_metric,
            p99_metric,
            p999_metric: tail_999_metric,
            max_ns: histogram.max(),
            p95_suppressed,
            p99_suppressed,
            p999_suppressed: tail_999_suppressed,
        }
    }

    /// Formats every quantile with its sample count `N` printed beside it,
    /// clearly labelling suppressed small-sample quantiles.
    #[must_use]
    pub fn format_inline(&self) -> String {
        let n = self.sample_count;
        let fmt_opt = |label: &str, val: Option<u64>, suppressed: Option<&str>| -> String {
            match val {
                Some(ns) => format!("{label}={:.3}ms (N={n})", ns_to_ms(ns)),
                None => match suppressed {
                    Some(reason) => format!("{label}={reason}"),
                    None => format!("{label}=n/a (N={n})"),
                },
            }
        };
        let mut out = String::new();
        let _ = write!(
            out,
            "{}, {}, {}, {}, max={} (N={n})",
            fmt_opt("p50", self.p50_ns, None),
            fmt_opt("p95", self.p95_ns, self.p95_suppressed.as_deref()),
            fmt_opt("p99", self.p99_ns, self.p99_suppressed.as_deref()),
            fmt_opt("p99.9", self.p999_ns, self.p999_suppressed.as_deref()),
            self.max_ns
                .map_or_else(|| "n/a".to_owned(), |ns| format!("{:.3}ms", ns_to_ms(ns))),
        );
        out
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond-to-millisecond display formatting fits cleanly in f64"
)]
pub(crate) fn ns_to_ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

/// Merges a non-empty slice of [`HdrHistogram`]s strictly by bucket summation
/// (never averaging percentiles).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if `histograms` is empty or
/// geometries disagree.
pub fn merge_histograms(histograms: &[HdrHistogram]) -> Result<HdrHistogram, MicroError> {
    let Some((first, rest)) = histograms.split_first() else {
        return Err(MicroError::InvalidArgument(
            "cannot merge an empty slice of HdrHistograms".to_owned(),
        ));
    };
    let mut merged = first.clone();
    for hist in rest {
        merged.merge(hist)?;
    }
    Ok(merged)
}
