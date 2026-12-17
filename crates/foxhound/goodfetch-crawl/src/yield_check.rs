//! Minimum useful-document yield tracking, validation, URL normalization,
//! and report assembly (spec #4752, issues #4846 and #4847; ADRs 0029, 0054,
//! 0093, 0102 and 0139).
//!
//! When `crawl.yield.min_documents` is absent (`None`), every hot path
//! short-circuits without preparing or executing any SQLite statement, adding
//! zero overhead to disabled crawls.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use goodfetch_dataset::{Checked, Datasets};
use goodfetch_engine::CallError;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::outcomes::DatasetRecords;
use goodfetch_protocol::foxhound::settings::DATASET_RECORDS;
use goodfetch_protocol::foxhound::yield_check::{
    CRAWL_YIELD_ELIGIBILITY, CRAWL_YIELD_MIN_DOCUMENTS, CRAWL_YIELD_NORMALIZE_URL,
    CRAWL_YIELD_OUTPUT, MAX_YIELD_REPORT_IDENTITIES, YIELD_EVIDENCE_UNAVAILABLE, YIELD_SHORTFALL,
    YieldEndingSnapshot, YieldReport, YieldStatus, build_comparison_input,
};
use goodfetch_protocol::run::{AxisReason, Lifecycle, RunReport, Verdict};
use goodfetch_protocol::settings::{
    SETTING_INVALID, SETTING_NOT_APPLICABLE, SettingInvalidDetails, SettingNotApplicableDetails,
    SettingsLayer,
};
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// Maximum distinct prior ending snapshots retained in `yield_endings`.
const MAX_PRIOR_ENDINGS: usize = 32;

/// Which committed output qualifies a document for `crawl.yield.min_documents`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum YieldOutput {
    /// Any Dataset received at least one committed Record.
    Records,
    /// The named Dataset received at least one committed Record.
    Dataset(String),
    /// Any committed succeeded page request (even when `dataset.records` is off).
    Documents,
}

impl YieldOutput {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "records" => Ok(Self::Records),
            "documents" => Ok(Self::Documents),
            other => {
                if let Some(name) = other.strip_prefix("dataset:")
                    && !name.is_empty()
                {
                    return Ok(Self::Dataset(name.to_owned()));
                }
                Err(format!(
                    "`{}` must be `records`, `documents`, or `dataset:<name>`, not `{other}`.",
                    CRAWL_YIELD_OUTPUT.name
                ))
            }
        }
    }

    fn as_wire(&self) -> String {
        match self {
            Self::Records => "records".to_owned(),
            Self::Documents => "documents".to_owned(),
            Self::Dataset(name) => format!("dataset:{name}"),
        }
    }
}

/// Deterministic eligibility filter for `crawl.yield.min_documents`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum YieldEligibility {
    /// Any committed qualifying output.
    Committed,
    /// At least one committed Record has at least one non-null, non-empty field value.
    NonEmpty,
    /// Only work items carrying one of the listed Labels.
    Labels(Vec<String>),
    /// At least one committed Record has all listed fields present and non-null/non-empty.
    Fields(Vec<String>),
}

impl YieldEligibility {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "committed" => Ok(Self::Committed),
            "non_empty" => Ok(Self::NonEmpty),
            other => {
                if let Some(list) = other.strip_prefix("label:") {
                    let labels = split_non_empty(list);
                    if !labels.is_empty() {
                        return Ok(Self::Labels(labels));
                    }
                }
                if let Some(list) = other.strip_prefix("fields:") {
                    let fields = split_non_empty(list);
                    if !fields.is_empty() {
                        return Ok(Self::Fields(fields));
                    }
                }
                Err(format!(
                    "`{}` must be `committed`, `non_empty`, `label:<l1[,l2]>`, or `fields:<f1[,f2]>`, not `{other}`.",
                    CRAWL_YIELD_ELIGIBILITY.name
                ))
            }
        }
    }

    fn as_wire(&self) -> String {
        match self {
            Self::Committed => "committed".to_owned(),
            Self::NonEmpty => "non_empty".to_owned(),
            Self::Labels(labels) => format!("label:{}", labels.join(",")),
            Self::Fields(fields) => format!("fields:{}", fields.join(",")),
        }
    }
}

fn split_non_empty(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Final URL normalization rule for `crawl.yield.min_documents`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UrlNormalization {
    /// Lowercase scheme/host, drop default port, strip fragment, sort query parameters.
    Canonical,
    /// Like `Canonical`, plus strip the query string.
    StripQuery,
    /// Strip only the fragment, keeping scheme, host, path, and query as-is.
    Exact,
}

impl UrlNormalization {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "canonical" => Ok(Self::Canonical),
            "strip_query" => Ok(Self::StripQuery),
            "exact" => Ok(Self::Exact),
            other => Err(format!(
                "`{}` must be `canonical`, `strip_query`, or `exact`, not `{other}`.",
                CRAWL_YIELD_NORMALIZE_URL.name
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::StripQuery => "strip_query",
            Self::Exact => "exact",
        }
    }
}

/// Effective fixed-for-run yield policy cached once on the Run's leases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct YieldPolicy {
    pub(crate) minimum: u64,
    pub(crate) output: YieldOutput,
    pub(crate) eligibility: YieldEligibility,
    pub(crate) normalize_url: UrlNormalization,
}

impl YieldPolicy {
    /// Parses the effective policy from resolved Run settings, returning `None`
    /// when `crawl.yield.min_documents` is not declared.
    #[must_use]
    pub(crate) fn from_resolved(resolved: Option<&Resolved>) -> Option<Self> {
        let resolved = resolved?;
        let minimum = resolved
            .get::<Option<std::num::NonZeroU64>>(&CRAWL_YIELD_MIN_DOCUMENTS)?
            .get();
        let output = YieldOutput::parse(resolved.get::<&str>(&CRAWL_YIELD_OUTPUT))
            .unwrap_or(YieldOutput::Records);
        let eligibility = YieldEligibility::parse(resolved.get::<&str>(&CRAWL_YIELD_ELIGIBILITY))
            .unwrap_or(YieldEligibility::Committed);
        let normalize_url =
            UrlNormalization::parse(resolved.get::<&str>(&CRAWL_YIELD_NORMALIZE_URL))
                .unwrap_or(UrlNormalization::Canonical);
        Some(Self {
            minimum,
            output,
            eligibility,
            normalize_url,
        })
    }

    /// Parses the effective policy from the `fixed_settings` JSON map stored on
    /// the Run row, returning `None` when `crawl.yield.min_documents` is absent
    /// or zero.
    #[must_use]
    pub(crate) fn from_fixed_settings(fixed: &serde_json::Map<String, Value>) -> Option<Self> {
        let minimum = fixed
            .get(CRAWL_YIELD_MIN_DOCUMENTS.name)?
            .as_u64()
            .filter(|&n| n > 0)?;
        let output = fixed
            .get(CRAWL_YIELD_OUTPUT.name)
            .and_then(Value::as_str)
            .and_then(|s| YieldOutput::parse(s).ok())
            .unwrap_or(YieldOutput::Records);
        let eligibility = fixed
            .get(CRAWL_YIELD_ELIGIBILITY.name)
            .and_then(Value::as_str)
            .and_then(|s| YieldEligibility::parse(s).ok())
            .unwrap_or(YieldEligibility::Committed);
        let normalize_url = fixed
            .get(CRAWL_YIELD_NORMALIZE_URL.name)
            .and_then(Value::as_str)
            .and_then(|s| UrlNormalization::parse(s).ok())
            .unwrap_or(UrlNormalization::Canonical);
        Some(Self {
            minimum,
            output,
            eligibility,
            normalize_url,
        })
    }

    /// Reads the persisted [`YieldPolicy`] from `run.fixed_settings` on
    /// `connection`. Returns `Ok(None)` when `crawl.yield.min_documents` was
    /// not declared on the Run, and fails closed on SQLite or corrupt JSON
    /// errors.
    pub(crate) fn read_from_run_row(connection: &Connection) -> rusqlite::Result<Option<Self>> {
        let raw: String = connection
            .prepare_cached("SELECT fixed_settings FROM run")?
            .query_row([], |row| row.get(0))?;
        let fixed: serde_json::Map<String, Value> =
            serde_json::from_str(&raw).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        Ok(Self::from_fixed_settings(&fixed))
    }

    /// Whether a committed attempt with `label`, per-Dataset `counted` totals,
    /// and staged `records` qualifies for a useful-document credit.
    #[must_use]
    pub(crate) fn qualifies(
        &self,
        label: &str,
        counted: &[DatasetRecords],
        records: &Checked,
    ) -> bool {
        let output_ok = match &self.output {
            YieldOutput::Documents => true,
            YieldOutput::Records => counted.iter().any(|ds| ds.committed > 0),
            YieldOutput::Dataset(name) => counted
                .iter()
                .any(|ds| ds.dataset == *name && ds.committed > 0),
        };
        if !output_ok {
            return false;
        }
        match &self.eligibility {
            YieldEligibility::Committed => true,
            YieldEligibility::Labels(allowed) => allowed.iter().any(|item| item == label),
            YieldEligibility::NonEmpty => {
                self.any_matching_record(records, |obj| obj.values().any(is_non_empty_value))
            }
            YieldEligibility::Fields(required) => self.any_matching_record(records, |obj| {
                required
                    .iter()
                    .all(|field| obj.get(field).is_some_and(is_non_empty_value))
            }),
        }
    }

    fn any_matching_record(
        &self,
        records: &Checked,
        predicate: impl Fn(&serde_json::Map<String, Value>) -> bool,
    ) -> bool {
        records.records().iter().any(|pushed| {
            let dataset_matches = match &self.output {
                YieldOutput::Records | YieldOutput::Documents => true,
                YieldOutput::Dataset(name) => pushed.dataset == *name,
            };
            if !dataset_matches {
                return false;
            }
            match pushed.data.value() {
                Value::Object(map) => predicate(&map),
                _ => false,
            }
        })
    }

    /// Normalizes `raw_url` under this policy's URL normalization rule and
    /// hashes it into a minimal 128-bit hex identity digest (retaining no URL
    /// text or page content).
    #[must_use]
    pub(crate) fn normalize_and_hash(&self, raw_url: &str) -> String {
        let normalized = normalize_url(raw_url, self.normalize_url);
        let digest = Sha256::digest(normalized.as_bytes());
        data_encoding::HEXLOWER.encode(&digest[..16])
    }
}

fn is_non_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

/// Deterministically normalizes a final URL according to `mode`.
#[must_use]
pub(crate) fn normalize_url(raw_url: &str, mode: UrlNormalization) -> String {
    let trimmed = raw_url.trim();
    match mode {
        UrlNormalization::Exact => trimmed
            .split_once('#')
            .map_or(trimmed, |(before, _)| before)
            .to_owned(),
        UrlNormalization::Canonical | UrlNormalization::StripQuery => {
            let Ok(parsed) = goodfetch_frontier::Url::parse(trimmed) else {
                let without_frag = trimmed
                    .split_once('#')
                    .map_or(trimmed, |(before, _)| before);
                return if mode == UrlNormalization::StripQuery {
                    without_frag
                        .split_once('?')
                        .map_or(without_frag, |(before, _)| before)
                        .to_owned()
                } else {
                    without_frag.to_owned()
                };
            };
            let scheme = parsed.scheme().to_ascii_lowercase();
            let host = parsed
                .host_str()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let port_part = match (scheme.as_str(), parsed.port()) {
                ("http", Some(80)) | ("https", Some(443)) | (_, None) => String::new(),
                (_, Some(port)) => format!(":{port}"),
            };
            let path = if parsed.path().is_empty() {
                "/"
            } else {
                parsed.path()
            };
            let mut out = format!("{scheme}://{host}{port_part}{path}");
            if mode == UrlNormalization::Canonical
                && let Some(query) = parsed.query()
                && !query.is_empty()
            {
                let mut pairs: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
                pairs.sort_unstable();
                if !pairs.is_empty() {
                    out.push('?');
                    out.push_str(&pairs.join("&"));
                }
            }
            out
        }
    }
}

/// Validates effective yield settings and required output before any request
/// is sent (`crawl.start`, `batch.start`, `crawl.read`).
///
/// # Errors
///
/// Returns `setting_invalid` when syntax is invalid, or `setting_not_applicable`
/// when required output or eligibility cannot be produced under the crawl's
/// effective settings and declarations.
pub(crate) fn validate(
    resolved: &Resolved,
    labels: &BTreeMap<String, LabelDeclaration>,
    datasets: &Datasets,
) -> Result<(), CallError> {
    let output = YieldOutput::parse(resolved.get::<&str>(&CRAWL_YIELD_OUTPUT)).map_err(|msg| {
        setting_invalid(
            CRAWL_YIELD_OUTPUT.name,
            msg,
            "Use `records`, `documents`, or `dataset:<name>`.",
        )
    })?;
    let eligibility = YieldEligibility::parse(resolved.get::<&str>(&CRAWL_YIELD_ELIGIBILITY))
        .map_err(|msg| {
            setting_invalid(
                CRAWL_YIELD_ELIGIBILITY.name,
                msg,
                "Use `committed`, `non_empty`, `label:<l1[,l2]>`, or `fields:<f1[,f2]>`.",
            )
        })?;
    UrlNormalization::parse(resolved.get::<&str>(&CRAWL_YIELD_NORMALIZE_URL)).map_err(|msg| {
        setting_invalid(
            CRAWL_YIELD_NORMALIZE_URL.name,
            msg,
            "Use `canonical`, `strip_query`, or `exact`.",
        )
    })?;

    if resolved
        .get::<Option<std::num::NonZeroU64>>(&CRAWL_YIELD_MIN_DOCUMENTS)
        .is_none()
    {
        return Ok(());
    }

    validate_declared_yield(resolved, &output, &eligibility, labels, datasets)
}

fn setting_invalid(key: &str, message: String, fix: &str) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        message.clone(),
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason: message,
            limit: None,
            fix: Some(fix.to_owned()),
        },
    )
}

fn setting_not_applicable(key: &str, message: String, fix: String) -> CallError {
    CallError::new(
        &SETTING_NOT_APPLICABLE,
        message,
        &SettingNotApplicableDetails {
            key: key.to_owned(),
            layer: SettingsLayer::Run,
            fix,
        },
    )
}

fn validate_declared_yield(
    resolved: &Resolved,
    output: &YieldOutput,
    eligibility: &YieldEligibility,
    labels: &BTreeMap<String, LabelDeclaration>,
    datasets: &Datasets,
) -> Result<(), CallError> {
    let keeps_records = resolved.get::<bool>(&DATASET_RECORDS);
    let enable_records_fix = format!(
        "Enable `{}` or set `{}: documents`.",
        DATASET_RECORDS.name, CRAWL_YIELD_OUTPUT.name
    );
    match output {
        YieldOutput::Records if !keeps_records => {
            return Err(setting_not_applicable(
                CRAWL_YIELD_OUTPUT.name,
                format!(
                    "`{}` requires committed Records (`{}` = `records`), which is unavailable while `{}` is false.",
                    CRAWL_YIELD_MIN_DOCUMENTS.name, CRAWL_YIELD_OUTPUT.name, DATASET_RECORDS.name
                ),
                enable_records_fix,
            ));
        }
        YieldOutput::Dataset(name) => {
            if !keeps_records {
                return Err(setting_not_applicable(
                    CRAWL_YIELD_OUTPUT.name,
                    format!(
                        "`{}` requires Dataset `{name}`, which is unavailable while `{}` is false.",
                        CRAWL_YIELD_MIN_DOCUMENTS.name, DATASET_RECORDS.name
                    ),
                    enable_records_fix,
                ));
            }
            if !datasets.declarations().iter().any(|d| d.name == *name) {
                return Err(setting_not_applicable(
                    CRAWL_YIELD_OUTPUT.name,
                    format!(
                        "`{}` names Dataset `{name}`, which the crawl does not declare.",
                        CRAWL_YIELD_OUTPUT.name
                    ),
                    format!(
                        "Declare Dataset `{name}` or change `{}`.",
                        CRAWL_YIELD_OUTPUT.name
                    ),
                ));
            }
        }
        YieldOutput::Documents
            if matches!(
                eligibility,
                YieldEligibility::NonEmpty | YieldEligibility::Fields(_)
            ) =>
        {
            return Err(setting_not_applicable(
                CRAWL_YIELD_ELIGIBILITY.name,
                format!(
                    "`{}` requires Record field inspection, which is unavailable when `{}` is `documents`.",
                    CRAWL_YIELD_ELIGIBILITY.name, CRAWL_YIELD_OUTPUT.name
                ),
                format!(
                    "Set `{}: records` or `{}: committed`.",
                    CRAWL_YIELD_OUTPUT.name, CRAWL_YIELD_ELIGIBILITY.name
                ),
            ));
        }
        _ => {}
    }

    if let YieldEligibility::Labels(required) = eligibility {
        for label in required {
            if !labels.contains_key(label) {
                return Err(setting_not_applicable(
                    CRAWL_YIELD_ELIGIBILITY.name,
                    format!(
                        "`{}` names Label `{label}`, which the crawl does not declare.",
                        CRAWL_YIELD_ELIGIBILITY.name
                    ),
                    format!(
                        "Declare Label `{label}` or update `{}`.",
                        CRAWL_YIELD_ELIGIBILITY.name
                    ),
                ));
            }
        }
    }

    Ok(())
}

/// Inserts a qualifying document's minimal hashed identity inside the caller's
/// existing commit transaction (0 extra syncs, 0 extra batches), scoped to
/// `domain_key` for bounded per-domain handoff export.
pub(crate) fn record_useful_document(
    connection: &Connection,
    policy: &YieldPolicy,
    domain_key: &str,
    final_url: &str,
    ended_at: SystemTime,
) -> rusqlite::Result<()> {
    let identity = policy.normalize_and_hash(final_url);
    let recorded_at = ended_at
        .duration_since(UNIX_EPOCH)
        .map_or(0_i64, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    connection
        .prepare_cached(
            "INSERT OR IGNORE INTO useful_documents (identity, recorded_at, domain_key)
             VALUES (?1, ?2, ?3)",
        )?
        .execute((&identity, recorded_at, domain_key))?;
    Ok(())
}

/// Installs transferred minimal hashed identities for `domain_key` during
/// Partition domain handoff inside the existing handoff transaction (0 extra
/// syncs/batches). Does nothing when `identities` is empty.
pub(crate) fn insert_identities(
    connection: &Connection,
    domain_key: &str,
    identities: &[String],
) -> rusqlite::Result<()> {
    if identities.is_empty() {
        return Ok(());
    }
    let mut stmt = connection.prepare_cached(
        "INSERT OR IGNORE INTO useful_documents (identity, recorded_at, domain_key)
         VALUES (?1, 0, ?2)",
    )?;
    for identity in identities {
        stmt.execute((identity.as_str(), domain_key))?;
    }
    Ok(())
}

fn has_table(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1")?
        .query_row([name], |_| Ok(()))
        .optional()?
        .is_some())
}

fn is_partition_member(connection: &Connection) -> rusqlite::Result<bool> {
    if !has_table(connection, "partitioned_crawl_membership")? {
        return Ok(false);
    }
    Ok(connection
        .prepare_cached("SELECT 1 FROM partitioned_crawl_membership WHERE id = 1")?
        .query_row([], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Reads recorded minimal identity digests scoped to `domain_key` in
/// deterministic sorted order (returns empty when `useful_documents` is absent).
pub(crate) fn read_domain_identities(
    connection: &Connection,
    domain_key: &str,
) -> rusqlite::Result<Vec<String>> {
    if !has_table(connection, "useful_documents")? {
        return Ok(Vec::new());
    }
    connection
        .prepare_cached(
            "SELECT identity FROM useful_documents WHERE domain_key = ?1 ORDER BY identity",
        )?
        .query_map([domain_key], |row| row.get::<_, String>(0))?
        .collect()
}

/// Reads the exact count of recorded qualifying documents when `useful_documents`
/// exists; returns `Ok(None)` when the table is missing so missing evidence is
/// reported as `Unavailable` rather than invented as proven zero (#4846).
fn read_qualified_count_required(connection: &Connection) -> rusqlite::Result<Option<u64>> {
    if !has_table(connection, "useful_documents")? {
        return Ok(None);
    }
    let count: i64 = connection
        .prepare_cached("SELECT COUNT(*) FROM useful_documents")?
        .query_row([], |row| row.get(0))?;
    Ok(Some(u64::try_from(count).unwrap_or(0)))
}

/// Reads at most `limit` identity digests in deterministic sorted order for
/// bounded Partition union aggregation (STYLE.md / ADR 0040).
fn read_identities_bounded(connection: &Connection, limit: usize) -> rusqlite::Result<Vec<String>> {
    let cap = i64::try_from(limit).unwrap_or(i64::MAX);
    connection
        .prepare_cached("SELECT identity FROM useful_documents ORDER BY identity LIMIT ?1")?
        .query_map([cap], |row| row.get::<_, String>(0))?
        .collect()
}

/// Reads preserved prior ending snapshots, oldest first.
pub(crate) fn read_prior_endings(
    connection: &Connection,
) -> rusqlite::Result<Vec<YieldEndingSnapshot>> {
    let exists = connection
        .prepare_cached(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'yield_endings'",
        )?
        .query_row([], |_| Ok(()))
        .optional()?
        .is_some();
    if !exists {
        return Ok(Vec::new());
    }
    let rows: Vec<String> = connection
        .prepare_cached("SELECT yield_json FROM yield_endings ORDER BY position ASC")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut snapshots = Vec::with_capacity(rows.len());
    for raw in rows {
        if let Ok(snapshot) = serde_json::from_str::<YieldEndingSnapshot>(&raw) {
            snapshots.push(snapshot);
        }
    }
    Ok(snapshots)
}

/// Persists a terminal ending snapshot inside the existing run-end transaction
/// (when the connection is writable), deduplicating identical snapshots while
/// keeping distinct stop/resume endings that occur within the same millisecond.
fn record_ending(connection: &Connection, snapshot: &YieldEndingSnapshot) -> rusqlite::Result<()> {
    if connection.is_readonly(rusqlite::MAIN_DB).unwrap_or(true) {
        return Ok(());
    }
    let ended_at_ms = snapshot
        .ended_at
        .duration_since(UNIX_EPOCH)
        .map_or(0_i64, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let json = serde_json::to_string(snapshot).expect("invariant: YieldEndingSnapshot encodes");
    let exists = connection
        .prepare_cached(
            "SELECT 1 FROM yield_endings
             WHERE ended_at = ?1 AND lifecycle = ?2 AND yield_json = ?3
             LIMIT 1",
        )?
        .query_row(
            (ended_at_ms, snapshot.lifecycle.as_str(), &json),
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists {
        return Ok(());
    }
    connection
        .prepare_cached(
            "INSERT INTO yield_endings (ended_at, lifecycle, verdict, yield_json)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute((
            ended_at_ms,
            snapshot.lifecycle.as_str(),
            snapshot.verdict.as_str(),
            json,
        ))?;
    // Keep prior endings bounded within retention.
    let limit = i64::try_from(MAX_PRIOR_ENDINGS).unwrap_or(32);
    connection
        .prepare_cached(
            "DELETE FROM yield_endings WHERE position NOT IN (
                 SELECT position FROM yield_endings ORDER BY position DESC LIMIT ?1
             )",
        )?
        .execute([limit])?;
    Ok(())
}

/// Reads qualifying document count and (for Partition members only) bounded
/// identity digests. Returns an unavailable explanation on missing/unreadable state.
fn read_yield_evidence(
    connection: &Connection,
    run_id: &impl std::fmt::Display,
) -> Result<(u64, Vec<String>), &'static str> {
    let qualified = match read_qualified_count_required(connection) {
        Ok(Some(count)) => count,
        Ok(None) => {
            return Err("Yield evidence table `useful_documents` is absent from run state.");
        }
        Err(error) => {
            tracing::warn!(%error, %run_id, "useful_documents could not be read; marking yield evidence unavailable");
            return Err("Yield evidence could not be read from run state.");
        }
    };

    // Only Partition member reports carry bounded identities for cross-Partition
    // union aggregation; standalone crawl reports omit them (STYLE.md / ADR 0040).
    let identities = match is_partition_member(connection) {
        Ok(true) => match read_identities_bounded(connection, MAX_YIELD_REPORT_IDENTITIES) {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(%error, %run_id, "useful_documents identities could not be read; marking yield evidence unavailable");
                return Err("Yield identities could not be read from Partition run state.");
            }
        },
        Ok(false) => Vec::new(),
        Err(error) => {
            tracing::warn!(%error, %run_id, "partition membership could not be checked; omitting yield identities");
            Vec::new()
        }
    };

    Ok((qualified, identities))
}

/// Evaluates the Run's yield check inside `CrawlParts::finalize` (after every
/// `ReportPart::fill` and engine-level post-part Verdict checks such as
/// `UNCERTAIN_EFFECTS`) and attaches `yield_report` to `report.kind_parts`.
/// Never fails the whole report if reading yield evidence fails: records
/// `YieldStatus::Unavailable` and `needs_review` instead (unless already
/// `Rejected`).
pub(crate) fn apply_report(connection: &Connection, policy: &YieldPolicy, report: &mut RunReport) {
    let pre_yield_verdict = report.verdict.clone();
    let raw_prior_endings = read_prior_endings(connection).unwrap_or_default();
    let ended_at_ms = report
        .ended_at
        .duration_since(UNIX_EPOCH)
        .map_or(0_u128, |d| d.as_millis());

    let (qualified, identities) = match read_yield_evidence(connection, &report.run_id) {
        Ok(evidence) => evidence,
        Err(message) => {
            let prior_endings = filter_self_ending(
                raw_prior_endings,
                ended_at_ms,
                report.lifecycle,
                None,
                YieldStatus::Unavailable,
            );
            mark_unavailable(policy, prior_endings, report, message);
            return;
        }
    };

    let status = if report.lifecycle == Lifecycle::Running {
        YieldStatus::Running
    } else if qualified >= policy.minimum {
        YieldStatus::Passed
    } else {
        YieldStatus::Shortfall
    };

    let prior_endings = filter_self_ending(
        raw_prior_endings,
        ended_at_ms,
        report.lifecycle,
        Some(qualified),
        status,
    );

    if status == YieldStatus::Shortfall {
        report.verdict = Verdict::Rejected;
        report.verdict_reasons.push(AxisReason {
            code: YIELD_SHORTFALL.to_owned(),
            message: format!(
                "Committed {qualified} distinct qualifying document(s), below the declared minimum of {} (`{}`).",
                policy.minimum, CRAWL_YIELD_MIN_DOCUMENTS.name
            ),
            count: Some(qualified),
            call_id: None,
        });
    }

    let comparison = build_comparison_input(
        report.lifecycle,
        &report.verdict,
        report.completeness,
        Some(policy.minimum),
        Some(qualified),
        status,
    );

    if report.lifecycle != Lifecycle::Running {
        let snapshot = YieldEndingSnapshot {
            ended_at: report.ended_at,
            lifecycle: report.lifecycle,
            verdict: report.verdict.clone(),
            completeness: report.completeness,
            qualified: Some(qualified),
            status,
        };
        if let Err(error) = record_ending(connection, &snapshot) {
            tracing::warn!(%error, run_id = %report.run_id, "could not persist yield ending snapshot");
        }
    }

    let yield_report = YieldReport {
        minimum: policy.minimum,
        output: policy.output.as_wire(),
        eligibility: policy.eligibility.as_wire(),
        normalize_url: policy.normalize_url.as_str().to_owned(),
        qualified: Some(qualified),
        status,
        identities,
        pre_yield_verdict: Some(pre_yield_verdict),
        prior_endings,
        comparison: Some(comparison),
    };
    report.kind_parts.insert(
        "yield_report".to_owned(),
        serde_json::to_value(yield_report).expect("invariant: YieldReport encodes"),
    );
}

fn filter_self_ending(
    prior_endings: Vec<YieldEndingSnapshot>,
    ended_at_ms: u128,
    lifecycle: Lifecycle,
    qualified: Option<u64>,
    status: YieldStatus,
) -> Vec<YieldEndingSnapshot> {
    prior_endings
        .into_iter()
        .filter(|snap| {
            let snap_ms = snap
                .ended_at
                .duration_since(UNIX_EPOCH)
                .map_or(0_u128, |d| d.as_millis());
            !(snap_ms == ended_at_ms
                && snap.lifecycle == lifecycle
                && snap.qualified == qualified
                && snap.status == status)
        })
        .collect()
}

/// Applies yield unavailability when run state could not be written or read
/// (`CrawlParts::finalize_without_state` / `CrawlParts::finalize` fallback).
pub(crate) fn apply_without_state(report: &mut RunReport) {
    let Some(settings) = report.settings.as_ref() else {
        return;
    };
    let Some(minimum) = settings
        .iter()
        .find(|s| s.key == CRAWL_YIELD_MIN_DOCUMENTS.name)
        .and_then(|s| s.value.as_u64())
        .filter(|&n| n > 0)
    else {
        return;
    };
    let output = settings
        .iter()
        .find(|s| s.key == CRAWL_YIELD_OUTPUT.name)
        .and_then(|s| s.value.as_str())
        .and_then(|s| YieldOutput::parse(s).ok())
        .unwrap_or(YieldOutput::Records);
    let eligibility = settings
        .iter()
        .find(|s| s.key == CRAWL_YIELD_ELIGIBILITY.name)
        .and_then(|s| s.value.as_str())
        .and_then(|s| YieldEligibility::parse(s).ok())
        .unwrap_or(YieldEligibility::Committed);
    let normalize_url = settings
        .iter()
        .find(|s| s.key == CRAWL_YIELD_NORMALIZE_URL.name)
        .and_then(|s| s.value.as_str())
        .and_then(|s| UrlNormalization::parse(s).ok())
        .unwrap_or(UrlNormalization::Canonical);
    let policy = YieldPolicy {
        minimum,
        output,
        eligibility,
        normalize_url,
    };
    mark_unavailable(
        &policy,
        Vec::new(),
        report,
        "The Run's state could not be written or read, so useful-document yield evidence is unavailable.",
    );
}

fn mark_unavailable(
    policy: &YieldPolicy,
    prior_endings: Vec<YieldEndingSnapshot>,
    report: &mut RunReport,
    message: &str,
) {
    let pre_yield_verdict = report.verdict.clone();
    report.needs_review(AxisReason {
        code: YIELD_EVIDENCE_UNAVAILABLE.to_owned(),
        message: message.to_owned(),
        count: None,
        call_id: None,
    });
    let comparison = build_comparison_input(
        report.lifecycle,
        &report.verdict,
        report.completeness,
        Some(policy.minimum),
        None,
        YieldStatus::Unavailable,
    );
    let yield_report = YieldReport {
        minimum: policy.minimum,
        output: policy.output.as_wire(),
        eligibility: policy.eligibility.as_wire(),
        normalize_url: policy.normalize_url.as_str().to_owned(),
        qualified: None,
        status: YieldStatus::Unavailable,
        identities: Vec::new(),
        pre_yield_verdict: Some(pre_yield_verdict),
        prior_endings,
        comparison: Some(comparison),
    };
    report.kind_parts.insert(
        "yield_report".to_owned(),
        serde_json::to_value(yield_report).expect("invariant: YieldReport encodes"),
    );
}
