//! Typed Quality register manifest (`ci/quality-register.toml`, ADR 0140).
//!
//! This is the single source of truth read by `xtask register`, `xtask counts`,
//! `xtask floor-guard`, `xtask codegen`, `xtask affected`, `xtask gate`, and
//! `xtask compare`. `TESTING.md`'s Quality register tables are generated from
//! this manifest by `xtask codegen` and never parsed back.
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
    pub(crate) enforced_checks: Vec<EnforcedCheck>,
    #[serde(default, rename = "exception")]
    pub(crate) exceptions: Vec<Exception>,
    #[serde(default, rename = "row")]
    pub(crate) rows: Vec<Row>,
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
            Self::Perf => "`xtask perf`",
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
}

/// The row's recorded Today figure(s).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Today {
    #[serde(default)]
    pub(crate) value: Option<f64>,
    #[serde(default)]
    pub(crate) by_family: BTreeMap<String, f64>,
    #[serde(default)]
    pub(crate) by_cell: BTreeMap<String, f64>,
    #[serde(default)]
    pub(crate) by_kind: BTreeMap<String, f64>,
    #[serde(default)]
    pub(crate) not_run_yet: Option<String>,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

impl Today {
    /// Whether this row has at least one numeric Today figure recorded.
    pub(crate) fn has_figure(&self) -> bool {
        self.value.is_some()
            || !self.by_family.is_empty()
            || !self.by_cell.is_empty()
            || !self.by_kind.is_empty()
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
    pub(crate) id: String,
    pub(crate) path: String,
    pub(crate) family: Families,
    pub(crate) unit: String,
    pub(crate) metric: String,
    pub(crate) tier: Tier,
    pub(crate) runs_at: RunsAt,
    pub(crate) scaling: Scaling,
    #[serde(default)]
    pub(crate) direction: Direction,
    pub(crate) contract: Contract,
    pub(crate) today: Today,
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
        if self.today.by_kind.is_empty() {
            vec![self.id.clone()]
        } else {
            self.today
                .by_kind
                .keys()
                .map(|kind| format!("{}.{kind}", self.id))
                .collect()
        }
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
        if let Some(kind) = kind {
            return self
                .today
                .by_kind
                .get(kind)
                .copied()
                .and_then(Limit::from_f64);
        }
        let cell_key = format!("{family}/{cell}");
        let raw = self
            .today
            .by_cell
            .get(&cell_key)
            .copied()
            .or_else(|| self.today.by_family.get(family).copied())
            .or(self.today.value)
            .or(self.contract.max)?;
        Limit::from_f64(raw)
    }

    /// Whether this row is a benchmark-family counted row (B1..B4).
    pub(crate) fn is_counts_family(&self) -> bool {
        self.family.as_slice().iter().any(|family| {
            family
                .strip_prefix('B')
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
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
            if row.id.trim().is_empty() {
                bail!("a [[row]] entry has an empty id");
            }
            if !seen_rows.insert(row.id.as_str()) {
                bail!("duplicate [[row]] id `{}`", row.id);
            }
            if !row.tolerance.is_finite() || row.tolerance < 0.0 {
                bail!("row `{}` has invalid tolerance {}", row.id, row.tolerance);
            }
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
            if let Some(ex_id) = &row.exception {
                let Some(exception) = exceptions_by_id.get(ex_id.as_str()) else {
                    bail!("row `{}` references unknown exception `{ex_id}`", row.id);
                };
                let names_row = exception.rules.iter().any(|rule| {
                    rule == &row.id
                        || row
                            .id
                            .strip_prefix(rule.as_str())
                            .is_some_and(|rest| rest.starts_with('.'))
                });
                if !names_row {
                    bail!(
                        "row `{}` references exception `{ex_id}`, whose rules {:?} do not name it",
                        row.id,
                        exception.rules
                    );
                }
            }
        }
        Ok(())
    }

    /// Looks up a row by exact id.
    pub(crate) fn row(&self, id: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.id == id)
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
            && row.today.by_kind.contains_key(kind)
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
        let tolerance = if row.tolerance > 0.0 {
            format!("{} %", format_number(row.tolerance * 100.0))
        } else {
            "0".to_owned()
        };
        let exception = row.exception.as_deref().unwrap_or("—");
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | `{}` | `{}` | {} | {} | {} | {} | {} |",
            escape_cell(&row.id),
            escape_cell(&row.path),
            escape_cell(&row.family.display()),
            row.scaling.label(),
            row.runs_at.label(),
            escape_cell(&row.contract.display()),
            escape_cell(&row.today.display()),
            row.direction.label(),
            tolerance,
            escape_cell(exception),
        );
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
