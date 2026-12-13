//! Typed Quality register manifest (`ci/quality-register.toml`, ADR 0140).
//!
//! This is the single source of truth read by `xtask register`, `xtask counts`,
//! `xtask floor-guard`, `xtask codegen`, `xtask affected`, `xtask gate`, and
//! `xtask compare`. `TESTING.md`'s Quality register tables are generated from
//! this manifest by `xtask codegen` and never parsed back.
//!
//! Size: one concern, the typed Quality register manifest: its schema types,
//! validation, Markdown table rendering, and floor-guard limit comparison all
//! operate directly on `QualityRegister` and its private fields.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

/// The typed Quality register manifest path relative to the workspace root.
pub(crate) const MANIFEST: &str = "ci/quality-register.toml";

/// The Markdown document holding the Floor text sections and generated tables.
pub(crate) const TESTING_FILE: &str = "TESTING.md";

/// The Quality register's heading line in [`TESTING_FILE`].
pub(crate) const SECTION: &str = "## Quality register";

/// Supported manifest schema version.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Competitive ratio rows permanently excluded from the internal Quality
/// register (ADR 0140 amendment of 2026-11-30; owned by Layer 3 competitive
/// harness under ADR 0025).
pub(crate) const FORBIDDEN_COMPETITIVE_ROWS: [&str; 5] = [
    "foxhound.spider_instruction_ratio",
    "foxhound.spider_instruction_ratio_at_defaults",
    "foxhound.spider_extraction_instruction_ratio",
    "foxhound.spider_extraction_instruction_ratio_filter_lists_off",
    "collie.playwright_command_ratio",
];

/// Thousandths scale used for exact deterministic comparisons in `xtask counts`:
/// every figure in the register has at most three decimal places.
const SCALE: u128 = 1_000;
const SCALE_F64: f64 = 1_000.0;
/// Largest exact integer representable in `f64` (`2^53`).
const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;

/// A row's limit, in thousandths per unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Limit(u128);

impl Limit {
    /// Constructs a [`Limit`] directly from thousandths.
    pub(crate) const fn from_thousandths(thousandths: u128) -> Self {
        Self(thousandths)
    }

    /// Converts a non-negative finite number with at most three decimal places
    /// into an exact thousandths [`Limit`].
    pub(crate) fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let scaled = value * SCALE_F64;
        let rounded = scaled.round();
        if (scaled - rounded).abs() > 1e-4 {
            return None;
        }
        if rounded > MAX_EXACT_F64_INT {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "non-negative finite rounded value bounded by 2^53"
        )]
        Some(Self(rounded as u128))
    }

    /// Raw thousandths representation.
    pub(crate) const fn thousandths(self) -> u128 {
        self.0
    }

    /// Whether `count` over `units` exceeds this limit (exact, zero tolerance).
    pub(crate) fn exceeded_by(self, count: u64, units: u64) -> bool {
        u128::from(count) * SCALE > self.0 * u128::from(units)
    }

    /// This limit widened by a fractional relative `tolerance` (for example,
    /// `0.005` for 0.5 %), rounded up so the stated tolerance is honored.
    pub(crate) fn with_tolerance(self, tolerance: f64) -> Self {
        if tolerance <= 0.0 || !tolerance.is_finite() {
            return self;
        }
        // Express tolerance in parts per million (rounded up) to keep integer
        // arithmetic exact and deterministic across platforms.
        let ppm = (tolerance * 1_000_000.0).ceil();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "positive finite tolerance scaled to parts per million"
        )]
        let ppm_u128 = ppm as u128;
        Self((self.0 * (1_000_000 + ppm_u128)).div_ceil(1_000_000))
    }

    /// `count` over `units`, rounded up to thousandths so a figure over its
    /// limit never prints as equal to it.
    pub(crate) fn figure(count: u64, units: u64) -> Self {
        Self((u128::from(count) * SCALE).div_ceil(u128::from(units)))
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (whole, fraction) = (self.0 / SCALE, self.0 % SCALE);
        if fraction == 0 {
            return write!(formatter, "{whole}");
        }
        let fraction = format!("{fraction:03}");
        write!(formatter, "{whole}.{}", fraction.trim_end_matches('0'))
    }
}

/// Complete typed Quality register manifest (`ci/quality-register.toml`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QualityRegister {
    pub(crate) version: u32,
    #[serde(default, rename = "enforced_check")]
    enforced_checks: Vec<EnforcedCheck>,
    #[serde(default, rename = "exception")]
    exceptions: Vec<Exception>,
    #[serde(default, rename = "row")]
    rows: Vec<Row>,
}

/// Comparison result between a benchmark ceiling in `xtask perf` and the
/// register row naming that benchmark.
pub(crate) enum BenchmarkCeiling {
    Missing,
    Matches,
    Differs { row_id: String, contract: String },
}

/// Kind of regression detected on an `[[exception]]` entry between base and head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExceptionRegression {
    Added,
    Weakened,
}

/// One policy/lint check enforced at the merge gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnforcedCheck {
    pub(crate) dimension: String,
    pub(crate) rule: String,
    pub(crate) checked_by: Vec<String>,
    #[serde(default)]
    pub(crate) checked_by_display: Option<String>,
    pub(crate) runs_at: String,
}

impl EnforcedCheck {
    pub(crate) fn checked_by_markdown(&self) -> String {
        if let Some(display) = &self.checked_by_display {
            return display.clone();
        }
        self.checked_by
            .iter()
            .map(|command| format!("`{command}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One dated Exception covering a gap between today's code and a Contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Exception {
    pub(crate) id: String,
    pub(crate) rules: Vec<String>,
    pub(crate) path: String,
    pub(crate) reason: String,
    pub(crate) owner: String,
    pub(crate) expires: String,
    pub(crate) removed_by: String,
}

/// Whether a row blocks the gate (`enforced`) or records trend telemetry
/// (`telemetry`) pre-`0.1.0` (ADR 0140 amendment of 2026-11-30).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tier {
    Enforced,
    Telemetry,
}

/// Which command executes and checks the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunsAt {
    CountsFast,
    CountsDeep,
    Perf,
}

impl RunsAt {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::CountsFast => "counts_fast",
            Self::CountsDeep => "counts_deep",
            Self::Perf => "perf",
        }
    }

    pub(crate) const fn default_checked_by(self) -> &'static str {
        match self {
            Self::CountsFast => "`just counts --fast`",
            Self::CountsDeep => "`just counts --deep`",
            Self::Perf => "`just perf`",
        }
    }
}

/// Affine cost scaling class `C(N) = a + b*N` (ADR 0140 amendment of
/// 2026-11-30).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scaling {
    PerEngine,
    PerRun,
    PerOrigin,
    MarginalSlope,
}

impl Scaling {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::PerEngine => "per_engine",
            Self::PerRun => "per_run",
            Self::PerOrigin => "per_origin",
            Self::MarginalSlope => "marginal_slope",
        }
    }
}

/// Ratchet direction for a row's measured figure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Direction {
    #[default]
    MustNotGrow,
    MustNotFall,
}

impl Direction {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::MustNotGrow => "must not grow",
            Self::MustNotFall => "must not fall",
        }
    }
}

/// One or more benchmark family names (`"B1"` or `["B1", "B4"]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Families {
    One(String),
    Many(Vec<String>),
}

impl Families {
    pub(crate) fn as_slice(&self) -> Vec<&str> {
        match self {
            Self::One(one) => vec![one.as_str()],
            Self::Many(many) => many.iter().map(String::as_str).collect(),
        }
    }

    pub(crate) fn display(&self) -> String {
        self.as_slice().join(", ")
    }
}

/// The row's ADR 0140 Cost contract cap (numeric cap and/or explanatory text).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Contract {
    #[serde(default)]
    pub(crate) max: Option<f64>,
    #[serde(default)]
    pub(crate) text: Option<String>,
}

impl Contract {
    pub(crate) fn display(&self) -> String {
        if let Some(text) = &self.text {
            return text.clone();
        }
        match self.max {
            Some(max) => format!("≤ {}", format_number(max)),
            None => "no cap (ratchet)".to_owned(),
        }
    }

    fn ceiling_max_u64(&self) -> Option<u64> {
        self.max
            .filter(|v| v.is_finite() && *v >= 0.0 && v.fract().abs() < 1e-9)
            .map(|v| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "checked non-negative integral f64"
                )]
                let int = v.round() as u64;
                int
            })
    }

    fn loosened_from(&self, was: &Self, direction: Direction) -> bool {
        if was == self {
            return false;
        }
        match (was.max, self.max) {
            (Some(was_max), Some(now_max)) if (was_max - now_max).abs() > f64::EPSILON => {
                match direction {
                    Direction::MustNotGrow => now_max > was_max,
                    Direction::MustNotFall => now_max < was_max,
                }
            }
            (Some(_), None) => true,
            (Some(_), Some(_)) | (None, None) => was.text != self.text,
            (None, Some(_)) => false,
        }
    }
}

/// The row's recorded Today figure(s).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Today {
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    by_family: BTreeMap<String, f64>,
    #[serde(default)]
    by_cell: BTreeMap<String, f64>,
    #[serde(default)]
    by_kind: BTreeMap<String, f64>,
    #[serde(default)]
    pub(crate) not_run_yet: Option<String>,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

fn figure_worsened(was: f64, now: f64, direction: Direction) -> bool {
    if (was - now).abs() <= f64::EPSILON {
        return false;
    }
    match direction {
        Direction::MustNotGrow => now > was,
        Direction::MustNotFall => now < was,
    }
}

fn map_worsened(
    was: &BTreeMap<String, f64>,
    now: &BTreeMap<String, f64>,
    direction: Direction,
) -> bool {
    for (key, was_val) in was {
        match now.get(key) {
            None => return true,
            Some(now_val) if figure_worsened(*was_val, *now_val, direction) => return true,
            Some(_) => {}
        }
    }
    false
}

impl Today {
    /// Whether this row has at least one numeric Today figure recorded.
    pub(crate) fn has_figure(&self) -> bool {
        self.value.is_some()
            || !self.by_family.is_empty()
            || !self.by_cell.is_empty()
            || !self.by_kind.is_empty()
    }

    /// Whether `kind` is a recorded per-kind Today figure.
    fn has_kind(&self, kind: &str) -> bool {
        self.by_kind.contains_key(kind)
    }

    /// The counter names `xtask counts` matches against a row with `row_id`:
    /// either `[row_id]` or `[<row_id>.<kind>, ...]` for per-kind rows.
    fn counted_names(&self, row_id: &str) -> Vec<String> {
        if self.by_kind.is_empty() {
            vec![row_id.to_owned()]
        } else {
            self.by_kind
                .keys()
                .map(|kind| format!("{row_id}.{kind}"))
                .collect()
        }
    }

    /// The recorded Today figure for `(family, cell)` (or for `<id>.<kind>`
    /// via `kind`), if one exists.
    fn figure_for(&self, family: &str, cell: &str, kind: Option<&str>) -> Option<f64> {
        if let Some(kind) = kind {
            return self.by_kind.get(kind).copied();
        }
        let cell_key = format!("{family}/{cell}");
        self.by_cell
            .get(&cell_key)
            .copied()
            .or_else(|| self.by_family.get(family).copied())
            .or(self.value)
    }

    /// Whether any recorded Today figure worsened from `was` to `self` under `direction`.
    fn worsened_from(&self, was: &Self, direction: Direction) -> bool {
        if was == self {
            return false;
        }
        // Going from unmeasured (`not_run_yet` / no numeric figures) to measured is
        // tightening (adoption), never a loosening.
        if !was.has_figure() {
            return false;
        }
        // Losing all numeric figures is a loosening.
        if !self.has_figure() {
            return true;
        }
        if let Some(was_val) = was.value {
            match self.value {
                None => return true,
                Some(now_val) if figure_worsened(was_val, now_val, direction) => return true,
                Some(_) => {}
            }
        }
        map_worsened(&was.by_family, &self.by_family, direction)
            || map_worsened(&was.by_cell, &self.by_cell, direction)
            || map_worsened(&was.by_kind, &self.by_kind, direction)
    }

    /// The primary numeric figures checked against `contract.max` (excludes
    /// cell-specific contract overrides such as `F1.tree_copies`'s
    /// `B4/single_attempt` when family-level figures exist).
    pub(crate) fn contract_checked_figures(&self) -> Vec<f64> {
        if let Some(value) = self.value {
            return vec![value];
        }
        if !self.by_family.is_empty() {
            return self.by_family.values().copied().collect();
        }
        if !self.by_kind.is_empty() {
            return self.by_kind.values().copied().collect();
        }
        self.by_cell.values().copied().collect()
    }

    pub(crate) fn display(&self) -> String {
        if let Some(ticket) = &self.not_run_yet {
            let mut text = format!("not run yet ({ticket})");
            if let Some(note) = &self.note {
                let _ = write!(text, "; {note}");
            }
            return text;
        }
        let mut parts = Vec::new();
        if let Some(value) = self.value {
            let formatted = format_number(value);
            if let Some(note) = &self.note {
                if note == "%" {
                    parts.push(format!("{formatted} %"));
                } else {
                    parts.push(format!("{formatted} {note}"));
                }
            } else {
                parts.push(formatted);
            }
            return parts.join(", ");
        }
        for (family, value) in &self.by_family {
            parts.push(format!("{family} {}", format_number(*value)));
        }
        for (cell, value) in &self.by_cell {
            let label = cell.replace('/', " ");
            parts.push(format!("{label} {}", format_number(*value)));
        }
        for (kind, value) in &self.by_kind {
            parts.push(format!("{kind} {}", format_number(*value)));
        }
        let mut joined = parts.join(", ");
        if let Some(note) = &self.note {
            if joined.is_empty() {
                joined.clone_from(note);
            } else {
                let _ = write!(joined, "; {note}");
            }
        }
        joined
    }
}

/// One row of the typed Quality register.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Row {
    id: String,
    pub(crate) path: String,
    family: Families,
    pub(crate) unit: String,
    pub(crate) metric: String,
    pub(crate) tier: Tier,
    runs_at: RunsAt,
    scaling: Scaling,
    #[serde(default)]
    direction: Direction,
    contract: Contract,
    today: Today,
    #[serde(default)]
    pub(crate) tolerance: f64,
    #[serde(default)]
    pub(crate) exception: Option<String>,
    #[serde(default)]
    pub(crate) benchmark: Option<String>,
    #[serde(default)]
    pub(crate) checked_by: Option<String>,
}

impl Row {
    /// The counter names `xtask counts` matches against this row: either
    /// `[self.id]` or `[<id>.<kind>, ...]` for per-kind rows such as
    /// `C3.commands`.
    pub(crate) fn counted_as(&self) -> Vec<String> {
        self.today.counted_names(&self.id)
    }

    /// The command(s) checking this row (backtick code spans).
    pub(crate) fn checked_by_text(&self) -> &str {
        self.checked_by
            .as_deref()
            .unwrap_or_else(|| self.runs_at.default_checked_by())
    }

    /// Effective limit for `(family, cell)` (or for `<id>.<kind>` via `kind`):
    /// Today figure when measured, else `contract.max`.
    pub(crate) fn limit_for(&self, family: &str, cell: &str, kind: Option<&str>) -> Option<Limit> {
        let raw = match kind {
            Some(_) => self.today.figure_for(family, cell, kind)?,
            None => self
                .today
                .figure_for(family, cell, None)
                .or(self.contract.max)?,
        };
        Limit::from_f64(raw)
    }

    /// Whether this row is a benchmark-family counted row (B1..B4).
    pub(crate) fn is_counts_family(&self) -> bool {
        self.matches_family(|family| {
            family
                .strip_prefix('B')
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
    }

    /// Whether any benchmark family on this row satisfies `predicate`.
    fn matches_family(&self, predicate: impl Fn(&str) -> bool) -> bool {
        self.family
            .as_slice()
            .iter()
            .any(|family| predicate(family))
    }

    /// Whether this row runs at `runs_at`.
    pub(crate) fn is_runs_at(&self, runs_at: RunsAt) -> bool {
        self.runs_at == runs_at
    }

    /// Whether this row uses affine marginal slope scaling.
    pub(crate) fn uses_marginal_slope(&self) -> bool {
        self.scaling == Scaling::MarginalSlope
    }

    /// The scalar Today value (if recorded) and its formatted display string.
    pub(crate) fn today_summary(&self) -> (Option<f64>, String) {
        (self.today.value, self.today.display())
    }

    fn matches_id(&self, id: &str) -> bool {
        self.id == id
    }

    fn has_kind(&self, kind: &str) -> bool {
        self.today.has_kind(kind)
    }

    fn is_competitive_ratio(&self) -> bool {
        FORBIDDEN_COMPETITIVE_ROWS.contains(&self.id.as_str())
            || self.id.starts_with("foxhound.spider_")
            || self.id == "collie.playwright_command_ratio"
    }

    fn competitive_ratio_id(&self) -> Option<&str> {
        self.is_competitive_ratio().then_some(self.id.as_str())
    }

    fn for_each_checked_command(&self, f: &mut impl FnMut(&str, &str)) {
        for command in code_spans(self.checked_by_text()) {
            f(&self.id, command);
        }
    }

    fn unwaived_over_contract(&self, waived: &BTreeSet<&str>) -> Option<(&str, f64, f64)> {
        let cap = self.contract.max?;
        if waived.contains(self.id.as_str()) {
            return None;
        }
        let over = self
            .today
            .contract_checked_figures()
            .into_iter()
            .find(|figure| *figure > cap)?;
        Some((self.id.as_str(), over, cap))
    }

    fn check_benchmark_ceiling(
        &self,
        subject: &str,
        max: u64,
        matches: &impl Fn(&str, &str) -> bool,
    ) -> Option<BenchmarkCeiling> {
        let span = self.benchmark.as_deref()?;
        if !matches(subject, span) {
            return None;
        }
        if self.contract.ceiling_max_u64() == Some(max) {
            Some(BenchmarkCeiling::Matches)
        } else {
            Some(BenchmarkCeiling::Differs {
                row_id: self.id.clone(),
                contract: self.contract.display(),
            })
        }
    }

    fn unheld_benchmark_id(&self, is_held: &impl Fn(&str) -> bool) -> Option<&str> {
        let span = self.benchmark.as_deref()?;
        let unheld =
            (span.starts_with("heap::") || span.starts_with("size-limit/")) && !is_held(span);
        unheld.then_some(self.id.as_str())
    }

    fn uncounted_enforced_id(
        &self,
        runs_at: Option<RunsAt>,
        selects: &impl Fn(&str, &str) -> bool,
        has_counter: &impl Fn(&str) -> bool,
    ) -> Option<&str> {
        if self.tier != Tier::Enforced || !self.is_counts_family() {
            return None;
        }
        if let Some(expected) = runs_at
            && self.runs_at != expected
        {
            return None;
        }
        if !self.matches_family(|family| selects(family, &self.id)) {
            return None;
        }
        let missing = !self.counted_as().iter().all(|name| has_counter(name));
        missing.then_some(self.id.as_str())
    }

    fn validate_basics<'a>(&'a self, seen_rows: &mut BTreeSet<&'a str>) -> Result<()> {
        if self.id.trim().is_empty() {
            bail!("a [[row]] entry has an empty id");
        }
        if !seen_rows.insert(self.id.as_str()) {
            bail!("duplicate [[row]] id `{}`", self.id);
        }
        if !self.tolerance.is_finite() || self.tolerance < 0.0 {
            bail!("row `{}` has invalid tolerance {}", self.id, self.tolerance);
        }
        Ok(())
    }

    fn validate_exception(&self, exceptions_by_id: &BTreeMap<&str, &Exception>) -> Result<()> {
        let Some(ex_id) = &self.exception else {
            return Ok(());
        };
        let Some(exception) = exceptions_by_id.get(ex_id.as_str()) else {
            bail!("row `{}` references unknown exception `{ex_id}`", self.id);
        };
        let names_row = exception.rules.iter().any(|rule| {
            rule == &self.id
                || self
                    .id
                    .strip_prefix(rule.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        });
        if !names_row {
            bail!(
                "row `{}` references exception `{ex_id}`, whose rules {:?} do not name it",
                self.id,
                exception.rules
            );
        }
        Ok(())
    }

    fn regressions_against<'a>(&'a self, now: Option<&Self>) -> Vec<(&'a str, &'static str)> {
        let Some(now) = now else {
            let reason = match self.tier {
                Tier::Enforced => "an enforced row was removed or demoted",
                Tier::Telemetry => "a measured row was removed",
            };
            return vec![(self.id.as_str(), reason)];
        };
        let mut out = Vec::new();
        if self.tier == Tier::Enforced && now.tier != Tier::Enforced {
            out.push((self.id.as_str(), "an enforced row was removed or demoted"));
        }
        if self.direction != now.direction {
            out.push((self.id.as_str(), "its Direction changed"));
        }
        if now.contract.loosened_from(&self.contract, self.direction) {
            out.push((self.id.as_str(), "its Contract got looser"));
        }
        if now.today.worsened_from(&self.today, self.direction) {
            out.push((self.id.as_str(), "its Today figure got worse"));
        }
        if now.tolerance > self.tolerance + f64::EPSILON {
            out.push((self.id.as_str(), "its tolerance got looser"));
        }
        if self.tier == Tier::Enforced && self.runs_at != now.runs_at {
            out.push((self.id.as_str(), "its Runs at changed"));
        }
        if self.tier == Tier::Enforced && self.checked_by_text() != now.checked_by_text() {
            out.push((self.id.as_str(), "its Checked by changed"));
        }
        out
    }

    fn write_markdown_row(&self, out: &mut String) {
        let tolerance = if self.tolerance > 0.0 {
            format!("{} %", format_number(self.tolerance * 100.0))
        } else {
            "0".to_owned()
        };
        let exception = self.exception.as_deref().unwrap_or("—");
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | `{}` | `{}` | {} | {} | {} | {} | {} |",
            escape_cell(&self.id),
            escape_cell(&self.path),
            escape_cell(&self.family.display()),
            self.scaling.label(),
            self.runs_at.label(),
            escape_cell(&self.contract.display()),
            escape_cell(&self.today.display()),
            self.direction.label(),
            tolerance,
            escape_cell(exception),
        );
    }
}

impl QualityRegister {
    /// Reads and validates `ci/quality-register.toml` from `root`.
    pub(crate) fn read(root: &Path) -> Result<Self> {
        let path = root.join(MANIFEST);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Parses and validates a Quality register TOML string.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let register: Self = toml::from_str(text)?;
        register.validate()?;
        Ok(register)
    }

    /// Structural validation enforced for every consumer.
    fn validate(&self) -> Result<()> {
        if self.version != SCHEMA_VERSION {
            bail!(
                "unsupported quality register schema version {} (expected {SCHEMA_VERSION})",
                self.version
            );
        }
        if self.rows.is_empty() {
            bail!("the Quality register declares no [[row]] entries");
        }
        let mut seen_rows = BTreeSet::new();
        for row in &self.rows {
            row.validate_basics(&mut seen_rows)?;
        }
        let mut exceptions_by_id = BTreeMap::new();
        for exception in &self.exceptions {
            if exception.id.trim().is_empty() {
                bail!("an [[exception]] entry has an empty id");
            }
            if exceptions_by_id
                .insert(exception.id.as_str(), exception)
                .is_some()
            {
                bail!("duplicate [[exception]] id `{}`", exception.id);
            }
        }
        for row in &self.rows {
            row.validate_exception(&exceptions_by_id)?;
        }
        Ok(())
    }

    /// Looks up a row by exact id.
    pub(crate) fn row(&self, id: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.matches_id(id))
    }

    /// Looks up a row matching a counted name (`F1.parses` or `C3.commands.click`),
    /// returning `(row, optional_kind)`.
    pub(crate) fn resolve_counted<'a>(
        &'a self,
        name: &'a str,
    ) -> Option<(&'a Row, Option<&'a str>)> {
        if let Some(row) = self.row(name) {
            return Some((row, None));
        }
        if let Some((base, kind)) = name.rsplit_once('.')
            && let Some(row) = self.row(base)
            && row.has_kind(kind)
        {
            return Some((row, Some(kind)));
        }
        None
    }

    /// Looks up the effective [`Limit`] for a counted row name in `(family, cell)`.
    pub(crate) fn limit(&self, name: &str, family: &str, cell: &str) -> Option<Limit> {
        let (row, kind) = self.resolve_counted(name)?;
        row.limit_for(family, cell, kind)
    }

    /// Row IDs of any forbidden competitive Spider/Playwright ratio rows present
    /// in the internal Quality register.
    pub(crate) fn competitive_ratio_row_ids(&self) -> Vec<&str> {
        self.rows
            .iter()
            .filter_map(Row::competitive_ratio_id)
            .collect()
    }

    /// Visits every `(subject, command)` pair for enforced checks and register rows
    /// (both enforced and telemetry).
    pub(crate) fn for_each_checked_command(&self, mut f: impl FnMut(&str, &str)) {
        for check in &self.enforced_checks {
            for command in &check.checked_by {
                f(&check.dimension, command);
            }
        }
        for row in &self.rows {
            row.for_each_checked_command(&mut f);
        }
    }

    /// Visits every `(id, expires, removed_by)` triple for declared Exceptions.
    pub(crate) fn for_each_exception(&self, mut f: impl FnMut(&str, &str, &str)) {
        for exception in &self.exceptions {
            f(&exception.id, &exception.expires, &exception.removed_by);
        }
    }

    /// Whether at least one row covers Shared path `path_id`.
    pub(crate) fn has_path(&self, path_id: &str) -> bool {
        self.rows.iter().any(|row| row.path == path_id)
    }

    /// Each row whose Today figure exceeds `contract.max` without a waiving Exception.
    pub(crate) fn unwaived_rows_above_contract(&self) -> Vec<(&str, f64, f64)> {
        let waived: BTreeSet<&str> = self
            .exceptions
            .iter()
            .flat_map(|ex| ex.rules.iter().map(String::as_str))
            .collect();
        self.rows
            .iter()
            .filter_map(|row| row.unwaived_over_contract(&waived))
            .collect()
    }

    /// Checks whether a register row names `subject`'s benchmark and agrees with `max`.
    pub(crate) fn check_benchmark_ceiling(
        &self,
        subject: &str,
        max: u64,
        matches: impl Fn(&str, &str) -> bool,
    ) -> BenchmarkCeiling {
        self.rows
            .iter()
            .find_map(|row| row.check_benchmark_ceiling(subject, max, &matches))
            .unwrap_or(BenchmarkCeiling::Missing)
    }

    /// Row IDs whose `heap::` or `size-limit/` benchmark has no ceiling held by `is_held`.
    pub(crate) fn unheld_benchmark_row_ids(&self, is_held: impl Fn(&str) -> bool) -> Vec<&str> {
        self.rows
            .iter()
            .filter_map(|row| row.unheld_benchmark_id(&is_held))
            .collect()
    }

    /// Enforced counted-family row IDs matching `runs_at` and `selects` that lack a counter.
    pub(crate) fn uncounted_enforced_row_ids(
        &self,
        runs_at: Option<RunsAt>,
        selects: impl Fn(&str, &str) -> bool,
        has_counter: impl Fn(&str) -> bool,
    ) -> Vec<&str> {
        self.rows
            .iter()
            .filter_map(|row| row.uncounted_enforced_id(runs_at, &selects, &has_counter))
            .collect()
    }

    /// Whether any row in the register counts `name`.
    pub(crate) fn holds_counter(&self, name: &str) -> bool {
        self.rows
            .iter()
            .any(|row| row.counted_as().iter().any(|counted| counted == name))
    }

    /// Enforced-check regressions in `self` relative to `base`.
    pub(crate) fn enforced_check_regressions_from<'a>(
        &self,
        base: &'a Self,
        rule_loosened: impl Fn(&str, &str) -> bool,
    ) -> Vec<(&'a str, &'static str)> {
        let head_by_dim: BTreeMap<&str, &EnforcedCheck> = self
            .enforced_checks
            .iter()
            .map(|check| (check.dimension.as_str(), check))
            .collect();
        let mut regressions = Vec::new();
        for was in &base.enforced_checks {
            let Some(now) = head_by_dim.get(was.dimension.as_str()) else {
                regressions.push((
                    was.dimension.as_str(),
                    "an enforced row was removed or demoted",
                ));
                continue;
            };
            if rule_loosened(&was.rule, &now.rule) {
                regressions.push((was.dimension.as_str(), "its Rule got looser"));
            }
            if was.checked_by != now.checked_by || was.checked_by_display != now.checked_by_display
            {
                regressions.push((was.dimension.as_str(), "its Checked by changed"));
            }
            if was.runs_at != now.runs_at {
                regressions.push((was.dimension.as_str(), "its Runs at changed"));
            }
        }
        regressions
    }

    /// Row regressions in `self` relative to `base`.
    pub(crate) fn row_regressions_from<'a>(&self, base: &'a Self) -> Vec<(&'a str, &'static str)> {
        let head_by_id: BTreeMap<&str, &Row> =
            self.rows.iter().map(|row| (row.id.as_str(), row)).collect();
        base.rows
            .iter()
            .flat_map(|was| was.regressions_against(head_by_id.get(was.id.as_str()).copied()))
            .collect()
    }

    /// Exception additions or weakenings in `self` relative to `base`.
    pub(crate) fn exception_regressions_from(
        &self,
        base: &Self,
    ) -> Vec<(&str, ExceptionRegression)> {
        let base_by_id: BTreeMap<&str, &Exception> = base
            .exceptions
            .iter()
            .map(|ex| (ex.id.as_str(), ex))
            .collect();
        let mut regressions = Vec::new();
        for now in &self.exceptions {
            let Some(was) = base_by_id.get(now.id.as_str()) else {
                regressions.push((now.id.as_str(), ExceptionRegression::Added));
                continue;
            };
            // ISO dates order lexicographically.
            let extended = now.expires > was.expires;
            let was_rules: BTreeSet<&str> = was.rules.iter().map(String::as_str).collect();
            let now_rules: BTreeSet<&str> = now.rules.iter().map(String::as_str).collect();
            let widened = !now_rules.is_subset(&was_rules);
            if extended || widened {
                regressions.push((now.id.as_str(), ExceptionRegression::Weakened));
            }
        }
        regressions
    }

    /// Renders compact Markdown tables for `TESTING.md` (between codegen
    /// markers). Never includes long prose walls.
    pub(crate) fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("### Enforced\n\n");
        out.push_str("Limits that fail the merge gate. Generated from [`ci/quality-register.toml`](ci/quality-register.toml) by `xtask codegen`.\n\n");
        out.push_str("| Dimension | Rule | Checked by | Runs at |\n");
        out.push_str("|---|---|---|---|\n");
        for check in &self.enforced_checks {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} |",
                escape_cell(&check.dimension),
                escape_cell(&check.rule),
                escape_cell(&check.checked_by_markdown()),
                escape_cell(&check.runs_at),
            );
        }

        let enforced_rows: Vec<&Row> = self
            .rows
            .iter()
            .filter(|row| row.tier == Tier::Enforced)
            .collect();
        let telemetry_rows: Vec<&Row> = self
            .rows
            .iter()
            .filter(|row| row.tier == Tier::Telemetry)
            .collect();

        if !enforced_rows.is_empty() {
            out.push_str("\n#### Counted work\n\n");
            out.push_str("Blocking internal invariants (`tier = \"enforced\"`). Historical per-row measurement notes live in [ADR 0140](docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md).\n\n");
            write_row_table(&mut out, &enforced_rows);
        }

        out.push_str("\n### Measured, not yet enforced\n\n");
        out.push_str("Ratcheted and trend rows (`tier = \"telemetry\"`) tracked pre-`0.1.0`.\n\n");
        write_row_table(&mut out, &telemetry_rows);

        out.push_str("\n### Exceptions\n\n");
        out.push_str("Dated gaps between today's code and ADR 0140 contracts. Each expires automatically unless removed or extended by the owner.\n\n");
        out.push_str("| ID | Rule | Path | Reason | Owner | Expires | Removed by |\n");
        out.push_str("|---|---|---|---|---|---|---|\n");
        for exception in &self.exceptions {
            let rules = exception
                .rules
                .iter()
                .map(|rule| {
                    if rule.contains(' ') {
                        rule.clone()
                    } else {
                        format!("`{rule}`")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} |",
                escape_cell(&exception.id),
                escape_cell(&rules),
                escape_cell(&exception.path),
                escape_cell(&exception.reason),
                escape_cell(&exception.owner),
                escape_cell(&exception.expires),
                escape_cell(&exception.removed_by),
            );
        }

        out
    }
}

fn write_row_table(out: &mut String, rows: &[&Row]) {
    out.push_str(
        "| Row | Path | Family | Scaling | Runs at | Contract | Today | Direction | Tolerance | Exception |\n",
    );
    out.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for row in rows {
        row.write_markdown_row(out);
    }
}

/// Extracts all backtick-delimited code spans from `text`.
pub(crate) fn code_spans(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

/// Formats a floating-point number cleanly without trailing zeros.
pub(crate) fn format_number(value: f64) -> String {
    if value.fract().abs() < 1e-9 && value.abs() < MAX_EXACT_F64_INT {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "checked integral value within exact f64 integer range (2^53)"
        )]
        return format!("{}", value.round() as i64);
    }
    let formatted = format!("{value:.6}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

/// Opening marker of the generated Quality register tables region in
/// `TESTING.md`.
pub(crate) const TESTING_BEGIN: &str = "<!-- xtask codegen: begin, Quality register tables from ci/quality-register.toml (ADR 0140). Never edit by hand; run `xtask codegen`. -->";

/// Closing marker of the generated Quality register tables region in
/// `TESTING.md`.
pub(crate) const TESTING_END: &str = "<!-- xtask codegen: end -->";

/// Replaces the marked generated region in `current` with `register`'s
/// rendered Markdown tables.
pub(crate) fn render_testing(current: &str, register: &QualityRegister) -> Result<String> {
    let Some(start) = current.find(TESTING_BEGIN) else {
        bail!("{TESTING_FILE} is missing the Quality register codegen begin marker");
    };
    let Some(end_offset) = current[start..].find(TESTING_END) else {
        bail!("{TESTING_FILE} is missing the Quality register codegen end marker");
    };
    let end = start + end_offset + TESTING_END.len();
    let end = current[end..].strip_prefix('\n').map_or(end, |_| end + 1);
    let tables = register.render_markdown();
    Ok(format!(
        "{}{TESTING_BEGIN}\n\n{tables}\n{TESTING_END}\n{}",
        &current[..start],
        &current[end..]
    ))
}

/// Updates the `today` figure of `row_id` in `ci/quality-register.toml` text
/// via `toml_edit`, preserving comments and formatting of every other entry.
pub(crate) fn update_row_today_value(
    toml_text: &str,
    row_id: &str,
    value: f64,
    note: Option<&str>,
) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = toml_text.parse().ok()?;
    let rows = doc.get_mut("row")?.as_array_of_tables_mut()?;
    let mut replaced = false;
    for table in rows.iter_mut() {
        if table.get("id").and_then(toml_edit::Item::as_str) != Some(row_id) {
            continue;
        }
        let mut today = toml_edit::InlineTable::new();
        let formatted: toml_edit::Value = format!("{value:.2}").parse().ok()?;
        today.insert("value", formatted);
        if let Some(note) = note {
            today.insert("note", toml_edit::Value::from(note));
        }
        table.insert("today", toml_edit::value(today));
        replaced = true;
        break;
    }
    replaced.then(|| doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_each_checked_command_visits_telemetry_rows() {
        let manifest = QualityRegister::parse(
            r#"
version = 1

[[row]]
id = "telemetry.dead_cmd"
path = "F1"
family = "B1"
unit = "pages"
metric = "dead command test"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 1 }
today = { value = 0 }
tolerance = 0
checked_by = "`just nonexistent-telemetry-recipe` and `xtask nonexistent-subcommand`"

[[row]]
id = "telemetry.default_perf"
path = "meta"
family = "perf"
unit = "bytes"
metric = "default perf command test"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
contract = { max = 1 }
today = { value = 0 }
tolerance = 0
"#,
        )
        .expect("parse synthetic register");

        let mut seen = Vec::new();
        manifest.for_each_checked_command(|subject, command| {
            seen.push((subject.to_owned(), command.to_owned()));
        });

        assert_eq!(
            seen,
            vec![
                (
                    "telemetry.dead_cmd".to_owned(),
                    "just nonexistent-telemetry-recipe".to_owned(),
                ),
                (
                    "telemetry.dead_cmd".to_owned(),
                    "xtask nonexistent-subcommand".to_owned(),
                ),
                ("telemetry.default_perf".to_owned(), "just perf".to_owned()),
            ]
        );
    }
}
