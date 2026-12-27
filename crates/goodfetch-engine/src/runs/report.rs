//! A Run's report, assembled by the engine when the Run ends (ADR 0102):
//! the three axes and their reasons from how it ended, its Usage from what
//! its run state counted and the Limits that apply to it, its warnings and
//! `nothingDone` from what its owners recorded while it ran, then each part
//! an area supplies through its composition value ([`ReportPart`]), and the
//! Verdict `needs_review` when a part left an Effect uncertain, all in
//! the transaction that writes its end, so that the report read back later
//! is the one answered. A live Run's owners record its warnings and why it
//! did nothing through [`ReportWarnings`], the value a function takes in
//! place of the Run's handle (ADR 0145).
//!
//! Size: one concern, Run report assembly, live report snapshots, warnings,
//! and redone/usage/masking helpers reading the Run's tables on one connection.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::plugin::approvals::Origin;
use goodfetch_protocol::run::completeness::{FAILED, STOPPED};
use goodfetch_protocol::run::warning::{NO_TRACE, PLUGIN_FIGURES};
use goodfetch_protocol::run::{
    AppliedLimit, AxisReason, Checkpoint, Completeness, EndingError, KindUsage, Lifecycle,
    NothingDone, PluginConfinement, PluginForm, PluginRun, PluginStreamUsage, PluginUnitUsage,
    PluginUsage, ProxyKindBytes, RedoneReport, RunId, RunKind, RunReport, RunUsage, RunWarning,
    StopReason, UNCERTAIN_EFFECTS, UsageAmount, Verdict,
};
use goodfetch_protocol::settings::{ExplainedSetting, WeakenedSetting};
use goodfetch_protocol::usage::{
    BROWSER_TIME, CACHE_HITS, MODEL_CALLS, MODEL_TOKENS, PAID_SOLVES, PLUGIN_CALLS,
    PLUGIN_STREAM_BYTES, PLUGIN_STREAM_TIME, PLUGIN_TIME, PLUGIN_UNITS, PROXY_BYTES, REQUESTS,
};
use rusqlite::{Connection, OptionalExtension as _};

use super::CompletenessReason;
use crate::mask::{Mask, Masks, Scope};
use crate::run_state::{RunState, RunStateError, Syncing};

/// The Usage kind of Paid fetches, which only Foxhound charges (ADR 0045),
/// named here since every Run's report carries them (ADR 0101).
const PAID_FETCH: &str = "paid_fetch";

/// The Verdict reason code when a Run's end could not be written to its run
/// state (for a non-storage error), so state-dependent checks were not read
/// (ADR 0029, issue 2549).
pub(super) const END_NOT_WRITTEN: &str = "end_not_written";

/// The Verdict reason code when a [`ReportPart`] failed to read its component
/// of the Run's report (`needs_review` unless another check already rejected;
/// spec #4752, #4846).
pub(super) const REPORT_PART_FAILED: &str = "report_part_failed";

/// What an area adds to a Run's report when the Run ends (ADR 0102), such
/// as a crawl's `requests` and `records`, the Plan's report or the Plugins
/// that ran: given through its composition value, it reads the Run's
/// committed state on `connection`, in the transaction that writes the
/// Run's end, and fills its part of `report`. A part it has nothing for
/// stays absent.
pub trait ReportPart: Send + Sync {
    /// Fills its part of `report`.
    ///
    /// # Errors
    ///
    /// When the Run's state cannot be read: the report then goes without
    /// this part, and the failure is logged.
    fn fill(&self, connection: &Connection, report: &mut RunReport) -> rusqlite::Result<()>;

    /// Applies any Verdict rule that depends only on the end facts (such as
    /// `weakened`) when the Run's end could not be written and its state was
    /// not read (ADR 0029, issue 2549).
    fn fill_without_state(&self, _kind: RunKind, _report: &mut RunReport) {}

    /// Runs after every part's [`fill`](Self::fill) and the engine's own
    /// post-part Verdict checks (such as uncertain Effects) have settled on
    /// `report`, so cross-cutting checks observe the final non-yield Verdict.
    fn finalize(&self, _connection: &Connection, _report: &mut RunReport) {}

    /// Counterpart to [`finalize`](Self::finalize) for [`unwritten`] reports,
    /// invoked after `END_NOT_WRITTEN` has been recorded on `report`.
    fn finalize_without_state(&self, _kind: RunKind, _report: &mut RunReport) {}
}

/// What an area adds to `config.explain` for a live Run (ADR 0103), such
/// as marking inherited Sinks that are inactive for the Run: given through
/// its composition value, it reads the Run's committed state on
/// `connection` and updates `explanation`.
pub trait ExplainPart: Send + Sync {
    /// Updates `explanation` from the live Run's `connection`.
    ///
    /// # Errors
    ///
    /// When the Run's state cannot be read: the explanation then goes
    /// without this part, and the failure is logged.
    fn fill(
        &self,
        connection: &Connection,
        explanation: &mut goodfetch_protocol::settings::SettingsExplanation,
    ) -> rusqlite::Result<()>;
}

/// What the engine knows of a Run's end beside its state.
pub(super) struct EndFacts {
    pub(super) run_id: RunId,
    pub(super) kind: RunKind,
    pub(super) lifecycle: Lifecycle,
    pub(super) stop_reason: Option<StopReason>,
    pub(super) started_at: SystemTime,
    pub(super) ended_at: SystemTime,
    pub(super) policy_version: Option<String>,
    pub(super) weakened: Vec<WeakenedSetting>,
    pub(super) settings: Option<Vec<ExplainedSetting>>,
    pub(super) checkpoint: Option<Checkpoint>,
    pub(super) limits: Vec<AppliedLimit>,
    pub(super) error: Option<EndingError>,
    /// Why a `finished` Run's driver found its results short of its scope,
    /// if it did (ADRs 0093, 0118 and 0120).
    pub(super) finished: Vec<CompletenessReason>,
    /// Diagnostic trace stop details if the Run's trace stopped for `critical`
    /// storage or a diagnostic write failure (ADRs 0031 and 0122), guaranteeing
    /// the `"no_trace"` warning is present even if the background warning task
    /// raced with the Run's end or snapshot.
    pub(super) no_trace: Option<crate::run_trace::TraceStopped>,
    /// Set to `Some("replay")` when the Run used `cache.mode: replay`
    /// (ADR 0046); `None` otherwise.
    pub(super) cache_mode: Option<String>,
}

/// The report answered when a Run's end could not be written to its run state
/// for a non-storage reason (ADR 0029, issue 2549): runs each part's fact-only
/// Verdict rules without reading run state, and never claims `verified`
/// because state-dependent Verdict checks (such as uncertain Effects) were
/// not read.
pub(super) fn unwritten(facts: &EndFacts, parts: &[Arc<dyn ReportPart>]) -> RunReport {
    let mut report = facts.bare();
    for part in parts {
        part.fill_without_state(facts.kind, &mut report);
    }
    report.needs_review(AxisReason {
        code: END_NOT_WRITTEN.to_owned(),
        message: "The Run's end was not written to its run state, so its state was not read to verify the Verdict."
            .to_owned(),
        count: None,
        call_id: None,
    });
    for part in parts {
        part.finalize_without_state(facts.kind, &mut report);
    }
    report
}

/// The `"no_trace"` warning emitted when a Run's diagnostic trace stops
/// (critical trace storage or a diagnostic write failure; ADRs 0031 and 0122).
pub(super) fn no_trace_warning(info: &crate::run_trace::TraceStopped) -> RunWarning {
    let message = match info.reason.as_str() {
        "write_failed" => format!(
            "The Run trace in `{}` stopped after a diagnostic write failed (no trace).",
            info.folder
        ),
        _ => format!(
            "The Run trace in `{}` stopped at the `critical` storage level (no trace).",
            info.folder
        ),
    };
    let mut details = serde_json::Map::new();
    details.insert(
        "reason".to_owned(),
        serde_json::Value::String(info.reason.clone()),
    );
    RunWarning {
        code: NO_TRACE.to_owned(),
        message,
        sessions: Vec::new(),
        folder: Some(info.folder.clone()),
        path: None,
        details: Some(details),
    }
}

/// The report of a Run that ended as `ended` says, from its state on
/// `connection` and each of `parts`.
///
/// # Errors
///
/// When the engine's own tables cannot be read.
pub(super) fn assemble(
    connection: &Connection,
    facts: &EndFacts,
    parts: &[Arc<dyn ReportPart>],
) -> rusqlite::Result<RunReport> {
    let usage = usage(connection, facts.limits.clone())?;
    let mut report = facts.bare();
    report.usage = usage;
    report.warnings = warnings(connection)?;
    if let Some(info) = &facts.no_trace
        && !report.warnings.iter().any(|warning| {
            warning.code == NO_TRACE && warning.folder.as_deref() == Some(info.folder.as_str())
        })
    {
        report.warnings.push(no_trace_warning(info));
    }
    report.nothing_done = nothing_done(connection)?;
    report.redone = redone(connection)?;
    report.clean_up_rules = crate::run_state::run_row::clean_up_rules_report(connection)?;
    report.plugins = run_plugins(connection)?;
    if !report.usage.plugin_units.is_empty()
        && !report
            .warnings
            .iter()
            .any(|warning| warning.code == PLUGIN_FIGURES)
    {
        report.warnings.push(RunWarning {
            code: PLUGIN_FIGURES.to_owned(),
            message: "Usage figures come from a Plugin.".to_owned(),
            sessions: Vec::new(),
            folder: None,
            path: None,
            details: None,
        });
    }
    for part in parts {
        if let Err(error) = part.fill(connection, &mut report) {
            tracing::warn!(%error, run_id = %report.run_id, "a part of the Run's report could not be read; marking review required");
            report.needs_review(AxisReason {
                code: REPORT_PART_FAILED.to_owned(),
                message: format!(
                    "A component of the Run's report could not be read, so the Verdict requires review: {error}"
                ),
                count: None,
                call_id: None,
            });
        }
    }
    let uncertain = report.uncertain_effects.as_ref().map_or(0, Vec::len);
    if uncertain > 0 {
        report.needs_review(AxisReason {
            code: UNCERTAIN_EFFECTS.to_owned(),
            message: format!(
                "{uncertain} Effect(s) left uncertain: a person says whether each happened."
            ),
            count: Some(u64::try_from(uncertain).expect("invariant: a count fits in u64")),
            call_id: None,
        });
    }
    for part in parts {
        part.finalize(connection, &mut report);
    }
    Ok(report)
}

/// Inputs for assembling a live report snapshot without ending the Run.
pub(super) struct SnapshotParams {
    pub(super) run_id: RunId,
    pub(super) now: SystemTime,
    pub(super) checkpoint: Option<Checkpoint>,
    pub(super) limits: Vec<AppliedLimit>,
    pub(super) no_trace: Option<crate::run_trace::TraceStopped>,
}

/// Reads a snapshot of a Run's report from its committed state without ending
/// it, or returns its stored report if it already ended (ADR 0139).
///
/// # Errors
///
/// When the Run's state cannot be read or decoded.
pub(super) fn snapshot(
    connection: &Connection,
    params: SnapshotParams,
    parts: &[Arc<dyn ReportPart>],
    masks: &Masks,
) -> rusqlite::Result<Option<RunReport>> {
    let SnapshotParams {
        run_id,
        now,
        checkpoint,
        limits,
        no_trace,
    } = params;
    let row = connection
        .prepare_cached(
            "SELECT kind, lifecycle, stop_reason, started_at, policy_version, weakened, report, ended_at FROM run",
        )?
        .query_row([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, crate::StoredTime>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<crate::StoredTime>>(7)?,
            ))
        })
        .optional()?;
    let Some((
        kind_raw,
        lifecycle_raw,
        stop_reason_raw,
        crate::StoredTime(started_at),
        policy_version,
        weakened_raw,
        stored_report,
        ended_at,
    )) = row
    else {
        return Ok(None);
    };
    if ended_at.is_some()
        && lifecycle_raw != Lifecycle::Running.as_str()
        && let Some(stored) = stored_report
    {
        let report: RunReport = serde_json::from_str(&stored).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        return Ok(Some(report));
    }
    let kind: RunKind = serde_json::from_str(&format!("\"{kind_raw}\"")).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let lifecycle: Lifecycle =
        serde_json::from_str(&format!("\"{lifecycle_raw}\"")).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    let stop_reason: Option<StopReason> = stop_reason_raw
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    let weakened: Vec<WeakenedSetting> = serde_json::from_str(&weakened_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let facts = EndFacts {
        run_id,
        kind,
        lifecycle,
        stop_reason,
        started_at,
        ended_at: now,
        policy_version,
        weakened,
        settings: None,
        checkpoint,
        limits,
        error: None,
        finished: Vec::new(),
        no_trace,
        cache_mode: None,
    };
    let report = assemble(connection, &facts, parts)?;
    Ok(masked_if_live(report, masks))
}

impl EndFacts {
    /// The report its facts alone give, with nothing read from the Run's
    /// state: what is answered when its end could not be written.
    pub(super) fn bare(&self) -> RunReport {
        let (completeness, completeness_reasons) =
            completeness(self.lifecycle, self.stop_reason.as_ref(), &self.finished);
        RunReport {
            run_id: self.run_id.clone(),
            lifecycle: self.lifecycle,
            stop_reason: self.stop_reason.clone(),
            verdict: Verdict::Verified,
            verdict_reasons: Vec::new(),
            completeness,
            completeness_reasons,
            started_at: self.started_at,
            ended_at: self.ended_at,
            usage: RunUsage {
                limits: self.limits.clone(),
                ..RunUsage::default()
            },
            weakened: self.weakened.clone(),
            plan: None,
            policy_version: self.policy_version.clone(),
            settings: self.settings.clone(),
            plugins: None,
            warnings: Vec::new(),
            recording: None,
            clean_up_rules: None,
            cache_mode: self.cache_mode.clone(),
            checkpoint: self.checkpoint.clone(),
            nothing_done: None,
            uncertain_effects: None,
            error: self.error.clone(),
            redone: None,
            kind_parts: serde_json::Map::new(),
        }
    }
}

/// The Completeness a Run's end gives, with its reasons (ADR 0029): a
/// finished Run's is the program's or the Frontier's to lower, as its
/// driver's reasons do, the worst of them winning, `incomplete` before
/// `unverified`.
fn completeness(
    lifecycle: Lifecycle,
    stop_reason: Option<&StopReason>,
    finished: &[CompletenessReason],
) -> (Completeness, Vec<AxisReason>) {
    match (lifecycle, stop_reason) {
        (Lifecycle::Finished, _) if !finished.is_empty() => (
            worst(finished),
            finished.iter().map(|given| given.reason.clone()).collect(),
        ),
        (Lifecycle::Finished | Lifecycle::Running, _) => (Completeness::Complete, Vec::new()),
        (Lifecycle::Stopped, Some(reason)) => (
            Completeness::Incomplete,
            vec![AxisReason {
                code: STOPPED.to_owned(),
                message: format!("It stopped early: {}.", stopped_for(reason)),
                count: None,
                call_id: None,
            }],
        ),
        (Lifecycle::Stopped, None) => (
            Completeness::Incomplete,
            vec![AxisReason {
                code: STOPPED.to_owned(),
                message: "It stopped early.".to_owned(),
                count: None,
                call_id: None,
            }],
        ),
        (Lifecycle::Failed, _) => (
            Completeness::Incomplete,
            vec![AxisReason {
                code: FAILED.to_owned(),
                message: "An error ended it before its end.".to_owned(),
                count: None,
                call_id: None,
            }],
        ),
    }
}

/// The worst Completeness `reasons` give: `incomplete` before
/// `unverified`, else `complete`.
fn worst(reasons: &[CompletenessReason]) -> Completeness {
    let gives = |completeness| {
        reasons
            .iter()
            .any(|reason| reason.completeness == completeness)
    };
    if gives(Completeness::Incomplete) {
        Completeness::Incomplete
    } else if gives(Completeness::Unverified) {
        Completeness::Unverified
    } else {
        Completeness::Complete
    }
}

/// What a stop reason says, for people.
fn stopped_for(reason: &StopReason) -> String {
    match reason {
        StopReason::Abort { by, .. } => format!("aborted by {}", by_name(*by)),
        StopReason::Pause => "paused".to_owned(),
        StopReason::Migrate => "migrated".to_owned(),
        StopReason::Timeout => "its `timeout.run` passed".to_owned(),
        StopReason::Drain => "its Daemon drained".to_owned(),
        StopReason::Limit(reached) => format!(
            "a Limit on {} {} was reached",
            reached.scope.kind, reached.usage_kind
        ),
        StopReason::LimitNotUnderstood(limit) => format!(
            "a Limit on {} {} this engine cannot evaluate covered it",
            limit.scope.kind, limit.usage_kind
        ),
        StopReason::LeadUnreachable => {
            "the Daemon group's Lead Daemon could not be reached for a new Slice".to_owned()
        }
        StopReason::EngineLost => "its engine was lost".to_owned(),
        StopReason::EnginePanicked => "its engine stopped on a bug".to_owned(),
        StopReason::Resources { resource, .. } => match resource {
            goodfetch_protocol::run::Resource::Memory => "memory ran out".to_owned(),
            goodfetch_protocol::run::Resource::Storage => "storage ran out".to_owned(),
        },
        StopReason::Unknown(member) => format!("stopped for `{}`", member.tag()),
        _ => "stopped".to_owned(),
    }
}

fn by_name(by: goodfetch_protocol::connection::StoppedBy) -> &'static str {
    match by {
        goodfetch_protocol::connection::StoppedBy::Person => "a person",
        goodfetch_protocol::connection::StoppedBy::Client => "its Client",
        goodfetch_protocol::connection::StoppedBy::Program => "its program",
        goodfetch_protocol::connection::StoppedBy::Browser => "its browser",
    }
}

/// What the Run used, from what its run state counted, with `limits`, the
/// Limits that apply to it, and its uncapped mark.
///
/// # Errors
///
/// When its run state cannot be read.
pub(super) fn usage(
    connection: &Connection,
    limits: Vec<AppliedLimit>,
) -> rusqlite::Result<RunUsage> {
    let mut usage = RunUsage {
        limits,
        uncapped: connection
            .prepare_cached("SELECT uncapped FROM run")
            .and_then(|mut cached| cached.query_row([], |row| row.get(0)))?,
        proxy_bytes_by_kind: proxy_bytes_by_kind(connection)?,
        plugins: plugins(connection)?,
        plugin_units: plugin_units(connection)?,
        plugin_streams: plugin_streams(connection)?,
        ..RunUsage::default()
    };
    read_usage_totals(connection, &mut usage)?;
    Ok(usage)
}

/// Reads a Run's usage counters from an arbitrary or partial SQLite run-state
/// `connection` (for example an offline/ended run file opened outside a live
/// engine), tolerating absent `run` / `run.uncapped`, `usage_parts`, or
/// `usage_totals` tables while applying the exact same usage aggregation as
/// [`usage`].
///
/// # Errors
///
/// When a present usage table cannot be read.
pub fn read_usage_from_connection(
    connection: &Connection,
    limits: Vec<AppliedLimit>,
) -> rusqlite::Result<RunUsage> {
    let mut usage = RunUsage {
        limits,
        ..RunUsage::default()
    };
    if has_sqlite_table(connection, "run")? && has_run_column(connection, "uncapped")? {
        usage.uncapped = connection
            .prepare_cached("SELECT uncapped FROM run")
            .and_then(|mut cached| cached.query_row([], |row| row.get(0)))
            .optional()?
            .unwrap_or(false);
    }
    if has_sqlite_table(connection, "usage_parts")? {
        usage.proxy_bytes_by_kind = proxy_bytes_by_kind(connection)?;
        usage.plugins = plugins(connection)?;
        usage.plugin_units = plugin_units(connection)?;
        usage.plugin_streams = plugin_streams(connection)?;
    }
    if has_sqlite_table(connection, "usage_totals")? {
        read_usage_totals(connection, &mut usage)?;
    }
    Ok(usage)
}

fn has_sqlite_table(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1")?
        .query_row([table], |row| row.get::<_, i64>(0))
        .optional()?
        .is_some())
}

fn has_run_column(connection: &Connection, column: &str) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("SELECT 1 FROM pragma_table_info('run') WHERE name = ?1 LIMIT 1")?
        .query_row([column], |row| row.get::<_, i64>(0))
        .optional()?
        .is_some())
}

fn read_usage_totals(connection: &Connection, usage: &mut RunUsage) -> rusqlite::Result<()> {
    let mut statement = connection.prepare_cached(
        "SELECT usage_kind, currency, amount FROM usage_totals ORDER BY usage_kind, currency",
    )?;
    let counted = statement.query_map([], |row| {
        let currency: String = row.get(1)?;
        let amount: i64 = row.get(2)?;
        Ok((
            row.get::<_, String>(0)?,
            (!currency.is_empty()).then_some(currency),
            u64::try_from(amount).unwrap_or(0),
        ))
    })?;
    for counted in counted {
        let (usage_kind, currency, amount) = counted?;
        match (usage_kind.as_str(), currency) {
            (MODEL_CALLS, None) => usage.model.counts.calls = amount,
            (MODEL_TOKENS, None) => usage.model.counts.tokens = amount,
            (BROWSER_TIME, None) => usage.browser_time = Duration::from_millis(amount),
            (PROXY_BYTES, None) => usage.proxy_bytes = amount,
            (PROXY_BYTES, Some(currency)) => usage.proxy_price.push(UsageAmount {
                currency: Some(currency),
                amount,
            }),
            (REQUESTS, None) => usage.requests = amount,
            (CACHE_HITS, None) => usage.cache_hits = amount,
            (PAID_SOLVES, currency) => usage.paid_solves.push(UsageAmount { currency, amount }),
            (PAID_FETCH, currency) => usage.paid_fetches.push(UsageAmount { currency, amount }),
            // `plugins`, `plugin_units` and `plugin_streams` hold them.
            (PLUGIN_CALLS | PLUGIN_TIME | PLUGIN_STREAM_BYTES | PLUGIN_STREAM_TIME, None)
            | (PLUGIN_UNITS, _) => {}
            (_, currency) => usage.other.push(KindUsage {
                usage_kind,
                currency,
                amount,
            }),
        }
    }
    Ok(())
}

/// What the Run sent and received through each proxy kind, cheapest kind
/// first, then any kind this engine does not name.
fn proxy_bytes_by_kind(connection: &Connection) -> rusqlite::Result<Vec<ProxyKindBytes>> {
    let mut statement =
        connection.prepare_cached("SELECT part, amount FROM usage_parts WHERE usage_kind = ?1")?;
    let mut kinds = statement
        .query_map([PROXY_BYTES], |row| {
            let amount: i64 = row.get(1)?;
            Ok(ProxyKindBytes {
                kind: row.get(0)?,
                bytes: u64::try_from(amount).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let order = |kind: &str| {
        ProxyKind::ALL
            .iter()
            .position(|known| known.as_str() == kind)
    };
    kinds.sort_by(|one, other| {
        (order(&one.kind).is_none(), order(&one.kind), &one.kind).cmp(&(
            order(&other.kind).is_none(),
            order(&other.kind),
            &other.kind,
        ))
    });
    Ok(kinds)
}

/// What the Run's calls into each implementation of a Plugin kind used, in
/// name order: the parts of `plugin_calls` and `plugin_time`.
fn plugins(connection: &Connection) -> rusqlite::Result<Vec<PluginUsage>> {
    let mut statement = connection.prepare_cached(
        "SELECT part, usage_kind, amount FROM usage_parts WHERE usage_kind IN (?1, ?2) ORDER BY part",
    )?;
    let parts = statement.query_map([PLUGIN_CALLS, PLUGIN_TIME], |row| {
        let amount: i64 = row.get(2)?;
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            u64::try_from(amount).unwrap_or(0),
        ))
    })?;
    let mut plugins: Vec<PluginUsage> = Vec::new();
    for part in parts {
        let (plugin, usage_kind, amount) = part?;
        if plugins.last().is_none_or(|last| last.plugin != plugin) {
            plugins.push(PluginUsage {
                plugin,
                calls: 0,
                time: 0,
            });
        }
        let usage = plugins
            .last_mut()
            .expect("invariant: the implementation's entry is the last");
        if usage_kind == PLUGIN_CALLS {
            usage.calls = amount;
        } else {
            usage.time = amount;
        }
    }
    Ok(plugins)
}

/// Opaque stream bytes and duration per destination (`host:port`), in
/// destination order: the parts of `plugin_stream_bytes` and
/// `plugin_stream_time` (ADR 0033, issue 833).
fn plugin_streams(connection: &Connection) -> rusqlite::Result<Vec<PluginStreamUsage>> {
    let mut statement = connection.prepare_cached(
        "SELECT part, usage_kind, amount FROM usage_parts WHERE usage_kind IN (?1, ?2) ORDER BY part",
    )?;
    let parts = statement.query_map([PLUGIN_STREAM_BYTES, PLUGIN_STREAM_TIME], |row| {
        let amount: i64 = row.get(2)?;
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            u64::try_from(amount).unwrap_or(0),
        ))
    })?;
    let mut streams: Vec<PluginStreamUsage> = Vec::new();
    for part in parts {
        let (destination, usage_kind, amount) = part?;
        if streams
            .last()
            .is_none_or(|last| last.destination != destination)
        {
            streams.push(PluginStreamUsage {
                destination,
                bytes: 0,
                time: 0,
            });
        }
        let usage = streams
            .last_mut()
            .expect("invariant: the destination's entry is the last");
        if usage_kind == PLUGIN_STREAM_BYTES {
            usage.bytes = amount;
        } else {
            usage.time = amount;
        }
    }
    Ok(streams)
}

/// What the Run used of each Plugin's declared spend units, in Plugin then
/// unit order: the parts of `plugin_units`.
fn plugin_units(connection: &Connection) -> rusqlite::Result<Vec<PluginUnitUsage>> {
    let mut statement = connection.prepare_cached(
        "SELECT part, amount FROM usage_parts WHERE usage_kind = ?1 ORDER BY part",
    )?;
    let rows = statement.query_map([PLUGIN_UNITS], |row| {
        let amount: i64 = row.get(1)?;
        Ok((row.get::<_, String>(0)?, u64::try_from(amount).unwrap_or(0)))
    })?;
    let mut by_key: BTreeMap<(String, String), (u64, Option<UsageAmount>)> = BTreeMap::new();
    for row in rows {
        let (part, amount) = row?;
        if let Some(rest) = part.strip_prefix("qty:")
            && let Some((plugin, unit)) = rest.split_once(':')
        {
            let entry = by_key
                .entry((plugin.to_owned(), unit.to_owned()))
                .or_insert((0, None));
            entry.0 = entry.0.saturating_add(amount);
        } else if let Some(rest) = part.strip_prefix("price:")
            && let Some((plugin, rest)) = rest.split_once(':')
            && let Some((currency, unit)) = rest.split_once(':')
        {
            let entry = by_key
                .entry((plugin.to_owned(), unit.to_owned()))
                .or_insert((0, None));
            entry.1 = Some(UsageAmount {
                currency: Some(currency.to_owned()),
                amount,
            });
        }
    }
    Ok(by_key
        .into_iter()
        .filter(|(_, (quantity, price))| {
            *quantity > 0 || price.as_ref().is_some_and(|priced| priced.amount > 0)
        })
        .map(|((plugin, unit), (quantity, price))| PluginUnitUsage {
            plugin,
            unit,
            quantity,
            price,
            from_plugin: true,
        })
        .collect())
}

/// Adds `delta` to what the Run used of `part` of `usage_kind`.
///
/// # Errors
///
/// When its run state cannot be written.
pub(super) fn count_part(
    connection: &Connection,
    usage_kind: &str,
    part: &str,
    delta: i64,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO usage_parts (usage_kind, part, amount) VALUES (?1, ?2, MAX(?3, 0))
         ON CONFLICT (usage_kind, part) DO UPDATE SET amount = MAX(amount + ?3, 0)",
        )
        .and_then(|mut cached| cached.execute((usage_kind, part, delta)))?;
    Ok(())
}

/// Adds `delta` to what the Run used of `usage_kind` in `currency`.
///
/// # Errors
///
/// When its run state cannot be written.
pub(super) fn count(
    connection: &Connection,
    usage_kind: &str,
    currency: Option<&str>,
    delta: i64,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO usage_totals (usage_kind, currency, amount) VALUES (?1, ?2, MAX(?3, 0))
         ON CONFLICT (usage_kind, currency) DO UPDATE SET amount = MAX(amount + ?3, 0)",
        )
        .and_then(|mut cached| cached.execute((usage_kind, currency.unwrap_or_default(), delta)))?;
    Ok(())
}

/// Masks `warning`'s `message`, `path`, and `details` in place as `Scope::Kept`,
/// returning `false` without panicking if an earlier panic interrupted `masks`
/// (ADR 0148).
pub(super) fn mask_warning_if_live(warning: &mut RunWarning, masks: &Masks) -> bool {
    if masks.is_interrupted() {
        return false;
    }
    let Some(message) = masks.apply_if_live(&warning.message, Scope::Kept) else {
        return false;
    };
    if let Cow::Owned(message) = message {
        warning.message = message;
    }
    if let Some(path) = &mut warning.path {
        let Some(masked) = masks.apply_if_live(path, Scope::Kept) else {
            return false;
        };
        if let Cow::Owned(masked) = masked {
            *path = masked;
        }
    }
    if let Some(details) = &mut warning.details {
        let mut value = serde_json::Value::Object(std::mem::take(details));
        if !masks.apply_value_if_live(&mut value, Scope::Kept) {
            return false;
        }
        if let serde_json::Value::Object(map) = value {
            *details = map;
        }
    }
    true
}

/// As [`masked`], returning `None` without panicking if an earlier panic
/// interrupted `masks` (ADR 0148), so engine shutdown never emits an unmasked
/// report or panics while stopping Runs.
pub(super) fn masked_if_live(report: RunReport, masks: &Masks) -> Option<RunReport> {
    let Ok(mut value) = serde_json::to_value(&report) else {
        return (!masks.is_interrupted()).then_some(report);
    };
    let unmasked = value.clone();
    if !masks.apply_value_if_live(&mut value, Scope::Kept) {
        return None;
    }
    if value == unmasked {
        return Some(report);
    }
    if let Ok(masked) = serde_json::from_value(value) {
        Some(masked)
    } else {
        let mut report = report;
        for warning in &mut report.warnings {
            if !mask_warning_if_live(warning, masks) {
                return None;
            }
        }
        Some(report)
    }
}

/// JSON-RPC notification method carrying one Run warning from a Browser host
/// back to its driving engine's Run report (ticket #753).
pub const RUN_WARNING_NOTIFICATION: &str = "$/run_warning";

/// A live Run's warnings for its report, and the record of why it did
/// nothing (ADR 0102), each written to its run state: a value a function
/// takes in place of the Run's handle (ADR 0145). Clones share it.
#[derive(Clone, Debug)]
pub struct ReportWarnings {
    state: RunState,
    /// The Run's mask, which every warning's message is masked by first.
    mask: Mask,
    /// Optional Browser-host mirror forwarding warnings back to the driving engine.
    mirror: Option<crate::run_trace::TraceMirror>,
}

impl ReportWarnings {
    /// The warnings of the Run whose run state `state` writes, masked by
    /// its `mask`, optionally mirroring warnings over a Browser host's
    /// connection.
    pub(super) fn new(
        state: RunState,
        mask: Mask,
        mirror: Option<crate::run_trace::TraceMirror>,
    ) -> Self {
        Self {
            state,
            mask,
            mirror,
        }
    }

    /// Hands `warning` over to the Run's report (ADR 0102): kept in its run
    /// state, in the order handed over, so a resume keeps it. A code of the
    /// warning table, or any other, is kept as it is.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes it.
    pub async fn warn(&self, warning: RunWarning) -> Result<(), RunStateError> {
        let warning = self.masked(warning);
        let mirrored = self.mirror.is_some().then(|| warning.clone());
        self.state
            .write(move |connection| warn(connection, &warning))
            .await?;
        if let (Some(mirror), Some(warning)) = (&self.mirror, mirrored) {
            mirror
                .send_notification(
                    RUN_WARNING_NOTIFICATION,
                    &serde_json::json!({ "warning": warning, "once": false }),
                )
                .await;
        }
        Ok(())
    }

    /// `warning` with every value a Run resolved masked, as what the engine
    /// keeps.
    fn masked(&self, mut warning: RunWarning) -> RunWarning {
        let masks = self.mask.masks();
        if let Cow::Owned(message) = masks.apply(&warning.message, Scope::Kept) {
            warning.message = message;
        }
        if let Some(path) = &mut warning.path
            && let Cow::Owned(masked) = masks.apply(path, Scope::Kept)
        {
            *path = masked;
        }
        if let Some(details) = &mut warning.details {
            let mut value = serde_json::Value::Object(std::mem::take(details));
            masks.apply_value(&mut value, Scope::Kept);
            if let serde_json::Value::Object(map) = value {
                *details = map;
            }
        }
        warning
    }

    /// Hands `warning` over to the Run's report unless it holds a warning
    /// of the same code for the same folder, or with no folder, already,
    /// such as one an earlier run epoch handed over before a resume.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a write already queued: the
    /// warning may still be handed over.
    pub async fn warn_once(&self, warning: RunWarning) -> Result<(), RunStateError> {
        self.warn_once_with(Syncing::Required, warning).await
    }

    /// Hands `warning` over as [`ReportWarnings::warn_once`] does, in the
    /// open batch, with no sync of its own: for a warning the Run hands
    /// over again each time it opens, such as one its settings decide,
    /// which a crash that loses it loses only until the resume (ADR 0142).
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// As [`ReportWarnings::warn_once`]'s.
    pub async fn warn_once_deferred(&self, warning: RunWarning) -> Result<(), RunStateError> {
        self.warn_once_with(Syncing::Deferred { charged: 0 }, warning)
            .await
    }

    /// Hands `warning` over as [`ReportWarnings::warn_once`] does, skipping
    /// the write without panicking if the engine's masks were interrupted
    /// (ADR 0148). Used when the engine's registry stops live Runs on a shared
    /// part's panic.
    pub(super) async fn warn_once_if_masks_live(
        &self,
        mut warning: RunWarning,
    ) -> Result<(), RunStateError> {
        if !mask_warning_if_live(&mut warning, self.mask.masks()) {
            return Ok(());
        }
        self.write_once_masked(Syncing::Required, warning).await
    }

    async fn warn_once_with(
        &self,
        syncing: Syncing,
        warning: RunWarning,
    ) -> Result<(), RunStateError> {
        let warning = self.masked(warning);
        self.write_once_masked(syncing, warning).await
    }

    async fn write_once_masked(
        &self,
        syncing: Syncing,
        warning: RunWarning,
    ) -> Result<(), RunStateError> {
        let mirrored = self.mirror.is_some().then(|| warning.clone());
        let inserted = self
            .state
            .write_with(syncing, move |connection| {
                if warned(connection, &warning.code, warning.folder.as_deref())? {
                    return Ok(false);
                }
                warn(connection, &warning)?;
                Ok(true)
            })
            .await?;
        if inserted && let (Some(mirror), Some(warning)) = (&self.mirror, mirrored) {
            mirror
                .send_notification(
                    RUN_WARNING_NOTIFICATION,
                    &serde_json::json!({ "warning": warning, "once": true }),
                )
                .await;
        }
        Ok(())
    }

    /// Records why the Run did nothing (ADR 0102), as its driver found it:
    /// no seed reached a handler, or a resume found nothing left. Its
    /// report says so.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes it.
    pub async fn nothing_done(&self, nothing_done: NothingDone) -> Result<(), RunStateError> {
        self.state
            .write(move |connection| record_nothing_done(connection, &nothing_done))
            .await
    }

    /// Adds `more` to how much work this resumed Run redid (ADRs 0122 and
    /// 0142), persisted in run state so its final report states the total.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes it.
    pub async fn record_redone(&self, more: RedoneReport) -> Result<(), RunStateError> {
        if more.is_empty() {
            return Ok(());
        }
        self.state
            .write(move |connection| add_redone(connection, more))
            .await
    }
}

/// Records `warning` among the Run's warnings, in the order handed over.
///
/// # Errors
///
/// When its run state cannot be written.
pub(super) fn warn(connection: &Connection, warning: &RunWarning) -> rusqlite::Result<()> {
    let sessions =
        serde_json::to_string(&warning.sessions).expect("invariant: Session names encode");
    let details = warning
        .details
        .as_ref()
        .map(|details| serde_json::to_string(details).expect("invariant: warning details encode"));
    connection
        .prepare_cached(
            "INSERT INTO warnings (code, message, sessions, folder, path, details) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .and_then(|mut cached| {
            cached.execute((
                &warning.code,
                &warning.message,
                sessions,
                &warning.folder,
                &warning.path,
                details,
            ))
        })?;
    Ok(())
}

/// Appends `warning` to an ended Run's persisted `warnings` table and stored
/// `report` JSON, idempotently: if `report.warnings` already holds an identical
/// warning, writes nothing. Masks `warning`'s `message`, `path`, and `details`
/// against `masks` at `Scope::Kept` before persisting; returns `Ok(false)`
/// without writing if `masks` were interrupted (ADR 0148) or if no ended report
/// is stored yet.
///
/// # Errors
///
/// When its run state cannot be read or written.
pub(super) fn append_ended_warning(
    connection: &Connection,
    warning: &RunWarning,
    masks: &Masks,
) -> rusqlite::Result<bool> {
    let mut masked = warning.clone();
    if !mask_warning_if_live(&mut masked, masks) {
        return Ok(false);
    }
    let stored: Option<String> = connection
        .prepare_cached("SELECT report FROM run WHERE ended_at IS NOT NULL")?
        .query_row([], |row| row.get(0))
        .optional()?
        .flatten();
    let Some(raw) = stored else {
        return Ok(false);
    };
    let mut report: RunReport = serde_json::from_str(&raw)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    if report.warnings.contains(&masked) {
        return Ok(true);
    }
    warn(connection, &masked)?;
    report.warnings.push(masked);
    let updated = serde_json::to_string(&report).expect("invariant: a Run report encodes");
    connection
        .prepare_cached("UPDATE run SET report = ?1 WHERE ended_at IS NOT NULL")?
        .execute([updated])?;
    Ok(true)
}

/// Whether the Run's report holds a warning of `code` for `folder`, or
/// with no folder when `folder` is none.
fn warned(connection: &Connection, code: &str, folder: Option<&str>) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM warnings WHERE code = ?1 AND folder IS ?2)")
        .and_then(|mut cached| cached.query_row((code, folder), |row| row.get(0)))
}

/// The Run's warnings, in the order handed over.
fn warnings(connection: &Connection) -> rusqlite::Result<Vec<RunWarning>> {
    let mut statement = connection.prepare_cached(
        "SELECT code, message, sessions, folder, path, details FROM warnings ORDER BY position",
    )?;
    let warnings = statement.query_map([], |row| {
        let sessions: String = row.get(2)?;
        let details: Option<String> = row.get(5)?;
        Ok(RunWarning {
            code: row.get(0)?,
            message: row.get(1)?,
            sessions: serde_json::from_str(&sessions)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
            folder: row.get(3)?,
            path: row.get(4)?,
            details: details
                .map(|raw| {
                    serde_json::from_str(&raw)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
                })
                .transpose()?,
        })
    })?;
    warnings.collect()
}

/// Records why the Run did nothing, as its driver found it.
///
/// # Errors
///
/// When its run state cannot be written.
fn record_nothing_done(
    connection: &Connection,
    nothing_done: &NothingDone,
) -> rusqlite::Result<()> {
    let text = serde_json::to_string(nothing_done).expect("invariant: `nothingDone` encodes");
    connection
        .prepare_cached("UPDATE run SET nothing_done = ?1")
        .and_then(|mut cached| cached.execute([text]))?;
    Ok(())
}

fn nothing_done(connection: &Connection) -> rusqlite::Result<Option<NothingDone>> {
    let text: Option<String> = connection
        .prepare_cached("SELECT nothing_done FROM run")
        .and_then(|mut cached| cached.query_row([], |row| row.get(0)))
        .optional()?
        .flatten();
    text.map(|text| {
        serde_json::from_str(&text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    })
    .transpose()
}

pub(super) fn add_redone(connection: &Connection, more: RedoneReport) -> rusqlite::Result<()> {
    if more.is_empty() {
        return Ok(());
    }
    let existing = redone(connection)?.unwrap_or_default();
    let combined = RedoneReport {
        attempts: existing.attempts.saturating_add(more.attempts),
        batch_writes: existing.batch_writes.saturating_add(more.batch_writes),
    };
    let text = serde_json::to_string(&combined).expect("invariant: `redone` encodes");
    connection
        .prepare_cached("UPDATE run SET redone = ?1")
        .and_then(|mut cached| cached.execute([text]))?;
    Ok(())
}

fn redone(connection: &Connection) -> rusqlite::Result<Option<RedoneReport>> {
    let text: Option<String> = connection
        .prepare_cached("SELECT redone FROM run")
        .and_then(|mut cached| cached.query_row([], |row| row.get(0)))
        .optional()?
        .flatten();
    text.map(|text| {
        serde_json::from_str::<RedoneReport>(&text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    })
    .transpose()
    .map(|opt| opt.filter(|r| !r.is_empty()))
}

/// Records a Plugin or SDK handler that ran in the Run's `run_plugins` table
/// (ADRs 0016, 0033 and 0104).
fn record_plugin(connection: &Connection, plugin: &PluginRun) -> rusqlite::Result<()> {
    let missing = serde_json::to_string(&plugin.confinement_missing)
        .expect("invariant: confinement_missing encodes");
    let origin = plugin.origin.map(Origin::as_str);
    connection
        .prepare_cached(
            "INSERT OR REPLACE INTO run_plugins \
             (name, form, kind, origin, digest, network_level, confinement, confinement_missing) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .and_then(|mut cached| {
            cached.execute((
                &plugin.name,
                plugin.form.as_str(),
                &plugin.kind,
                origin,
                &plugin.digest,
                &plugin.network_level,
                plugin.confinement.as_str(),
                missing,
            ))
        })?;
    Ok(())
}

/// Every Plugin recorded in the Run's `run_plugins` table, in name order;
/// `None` when none ran.
pub(super) fn run_plugins(connection: &Connection) -> rusqlite::Result<Option<Vec<PluginRun>>> {
    let mut statement = connection.prepare_cached(
        "SELECT name, form, kind, origin, digest, network_level, confinement, confinement_missing \
         FROM run_plugins ORDER BY name",
    )?;
    let rows = statement
        .query_map([], |row| {
            let form: String = row.get(1)?;
            let kind: Option<String> = row.get(2)?;
            let origin: Option<String> = row.get(3)?;
            let confinement: String = row.get(6)?;
            let missing: String = row.get(7)?;
            Ok(PluginRun {
                name: row.get(0)?,
                form: PluginForm::from_stored(&form),
                kind,
                origin: origin.as_deref().and_then(Origin::from_stored),
                digest: row.get(4)?,
                network_level: row.get(5)?,
                confinement: PluginConfinement::from_stored(&confinement),
                confinement_missing: serde_json::from_str(&missing)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((!rows.is_empty()).then_some(rows))
}

/// Records an accepted third-party Plugin digest change in the Run's state
/// and updates `run_plugins` to the accepted digest (ADR 0033).
pub(super) fn record_plugin_change_acceptance(
    connection: &Connection,
    run_epoch: u64,
    plugin: &str,
    previous_digest: &str,
    new_digest: Option<&str>,
    accepted_at: &str,
) -> rusqlite::Result<()> {
    let epoch = i64::try_from(run_epoch).unwrap_or(i64::MAX);
    connection
        .prepare_cached(
            "INSERT OR REPLACE INTO plugin_change_acceptances \
             (run_epoch, plugin, previous_digest, new_digest, accepted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .and_then(|mut cached| {
            cached.execute((epoch, plugin, previous_digest, new_digest, accepted_at))
        })?;
    connection
        .prepare_cached("UPDATE run_plugins SET digest = ?1 WHERE name = ?2")
        .and_then(|mut cached| cached.execute((new_digest, plugin)))?;
    Ok(())
}

/// Persists started Plugins into a live Run's [`RunState`] so
/// `RunReport::plugins` lists them when the Run ends (ADRs 0016 and 0033).
pub(super) struct RunPluginRecorder {
    state: RunState,
}

impl RunPluginRecorder {
    /// A recorder writing to `state`.
    pub(super) fn new(state: RunState) -> Arc<Self> {
        Arc::new(Self { state })
    }
}

impl crate::plugin_kinds::run_plugins::PluginRunRecorder for RunPluginRecorder {
    fn record(&self, plugin: PluginRun) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Err(error) = self
                .state
                .write(move |connection| record_plugin(connection, &plugin))
                .await
            {
                tracing::warn!(%error, "could not record started Plugin in run state");
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::plugin::approvals::Origin;
    use goodfetch_protocol::run::{PluginConfinement, PluginForm, PluginRun};

    use super::{record_plugin, run_plugins};

    /// Recording a Plugin at `direct` in `run_plugins` populates
    /// `RunReport::plugins` in name order when the Run report is assembled.
    ///
    /// Covers: story:7-56, story:7-25
    #[test]
    fn recorded_direct_plugin_appears_in_run_report_plugins() {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE run_plugins (
                    name TEXT NOT NULL PRIMARY KEY,
                    form TEXT NOT NULL DEFAULT 'process',
                    kind TEXT,
                    origin TEXT,
                    digest TEXT,
                    network_level TEXT NOT NULL,
                    confinement TEXT NOT NULL DEFAULT 'full',
                    confinement_missing TEXT NOT NULL DEFAULT '[]'
                ) STRICT",
            )
            .unwrap();
        assert_eq!(run_plugins(&connection).unwrap(), None);

        let direct = PluginRun {
            name: "pager".to_owned(),
            form: PluginForm::Process,
            kind: None,
            origin: Some(Origin::ThirdParty),
            digest: Some(
                "sha256:0000000000000000000000000000000000000000000000000000000000000001"
                    .to_owned(),
            ),
            network_level: "direct".to_owned(),
            confinement: PluginConfinement::Full,
            confinement_missing: Vec::new(),
        };
        record_plugin(&connection, &direct).unwrap();

        assert_eq!(run_plugins(&connection).unwrap(), Some(vec![direct]));
    }

    /// Recording a Bridge Sink marks `form: bridge_sink` and
    /// `confinement: container` in `RunReport::plugins`, and its container time
    /// appears in `usage.plugin_units`.
    ///
    /// Covers: story:7-214
    #[test]
    fn recorded_bridge_sink_and_container_time_appear_in_run_report() {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE run_plugins (
                    name TEXT NOT NULL PRIMARY KEY,
                    form TEXT NOT NULL DEFAULT 'process',
                    kind TEXT,
                    origin TEXT,
                    digest TEXT,
                    network_level TEXT NOT NULL,
                    confinement TEXT NOT NULL DEFAULT 'full',
                    confinement_missing TEXT NOT NULL DEFAULT '[]'
                ) STRICT;
                CREATE TABLE usage_parts (
                    usage_kind TEXT NOT NULL,
                    part TEXT NOT NULL,
                    amount INTEGER NOT NULL,
                    PRIMARY KEY (usage_kind, part)
                ) STRICT;",
            )
            .unwrap();

        let bridge = PluginRun {
            name: "warehouse".to_owned(),
            form: PluginForm::BridgeSink,
            kind: Some("sink".to_owned()),
            origin: Some(Origin::ThirdParty),
            digest: Some(
                "sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0"
                    .to_owned(),
            ),
            network_level: "direct".to_owned(),
            confinement: PluginConfinement::Container,
            confinement_missing: Vec::new(),
        };
        record_plugin(&connection, &bridge).unwrap();
        assert_eq!(run_plugins(&connection).unwrap(), Some(vec![bridge]));

        connection
            .prepare_cached(
                "INSERT INTO usage_parts (usage_kind, part, amount) VALUES (?1, ?2, ?3)",
            )
            .unwrap()
            .execute((super::PLUGIN_UNITS, "qty:warehouse:container_ms", 250_i64))
            .unwrap();
        let units = super::plugin_units(&connection).unwrap();
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].plugin, "warehouse");
        assert_eq!(units[0].unit, "container_ms");
        assert_eq!(units[0].quantity, 250);
    }

    fn ended_warning_db(
        dir: &std::path::Path,
    ) -> (rusqlite::Connection, goodfetch_protocol::run::RunReport) {
        let db = dir.join("ended-warning.sqlite");
        let connection = crate::sqlite_store::File::new(&db, None)
            .connect(crate::sqlite_store::Access::Create)
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE run (
                    ended_at TEXT,
                    report TEXT
                ) STRICT;
                CREATE TABLE warnings (
                    position INTEGER NOT NULL PRIMARY KEY,
                    code TEXT NOT NULL,
                    message TEXT NOT NULL,
                    sessions TEXT NOT NULL,
                    folder TEXT,
                    path TEXT,
                    details TEXT
                ) STRICT;",
            )
            .unwrap();
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let report = goodfetch_protocol::run::RunReport {
            run_id: goodfetch_protocol::run::RunId::parse("run-ended-mask").unwrap(),
            lifecycle: goodfetch_protocol::run::Lifecycle::Finished,
            stop_reason: None,
            verdict: goodfetch_protocol::run::Verdict::Verified,
            verdict_reasons: Vec::new(),
            completeness: goodfetch_protocol::run::Completeness::Complete,
            completeness_reasons: Vec::new(),
            started_at: now,
            ended_at: now,
            usage: goodfetch_protocol::run::RunUsage::default(),
            weakened: Vec::new(),
            plan: None,
            policy_version: None,
            settings: None,
            plugins: None,
            warnings: Vec::new(),
            recording: None,
            clean_up_rules: None,
            cache_mode: None,
            checkpoint: None,
            nothing_done: None,
            redone: None,
            uncertain_effects: None,
            error: None,
            kind_parts: serde_json::Map::new(),
        };
        let raw = serde_json::to_string(&report).unwrap();
        connection
            .prepare_cached("INSERT INTO run (ended_at, report) VALUES (?1, ?2)")
            .unwrap()
            .execute(("2026-12-16T00:00:00Z", raw))
            .unwrap();
        (connection, report)
    }

    #[test]
    fn append_ended_warning_masks_message_path_and_details_before_sqlite_write() {
        let dir = tempfile::tempdir().unwrap();
        let (connection, _) = ended_warning_db(dir.path());
        let masks = crate::mask::Masks::new();
        let run_mask = masks.for_run(crate::mask::Redaction::On);
        let secret = "super-secret-token-4881";
        run_mask.join(
            "api_key",
            &secrecy::SecretString::from(secret.to_owned()),
            crate::mask::Reach::Value,
        );

        let mut details = serde_json::Map::new();
        details.insert(
            "path".to_owned(),
            serde_json::json!(format!("/tmp/{secret}/out.warc")),
        );
        details.insert("reason".to_owned(), serde_json::json!("permission_denied"));
        details.insert(
            "note".to_owned(),
            serde_json::json!(format!("leak={secret}")),
        );
        let warning = goodfetch_protocol::run::RunWarning {
            code: "file_write_failed".to_owned(),
            message: format!("failed writing /tmp/{secret}/out.warc"),
            sessions: Vec::new(),
            folder: None,
            path: Some(format!("/tmp/{secret}/out.warc")),
            details: Some(details),
        };

        assert!(super::append_ended_warning(&connection, &warning, &masks).unwrap());

        let rows = super::warnings(&connection).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message, "failed writing /tmp/%api_key%/out.warc");
        assert_eq!(rows[0].path.as_deref(), Some("/tmp/%api_key%/out.warc"));
        let stored_details = rows[0].details.as_ref().unwrap();
        assert_eq!(
            stored_details.get("path"),
            Some(&serde_json::json!("/tmp/%api_key%/out.warc"))
        );
        assert_eq!(
            stored_details.get("note"),
            Some(&serde_json::json!("leak=%api_key%"))
        );

        let raw_report: String = connection
            .prepare_cached("SELECT report FROM run")
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert!(
            !raw_report.contains(secret),
            "secret leaked into run.report: {raw_report}"
        );
        assert!(
            raw_report.contains("%api_key%"),
            "masked placeholder missing: {raw_report}"
        );
    }

    #[test]
    fn append_ended_warning_skips_write_when_masks_are_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let (connection, _) = ended_warning_db(dir.path());
        let masks = crate::mask::Masks::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            masks.write_for_test(|| panic!("simulated panic interrupting masks"));
        }));
        assert!(masks.is_interrupted());

        let warning = goodfetch_protocol::run::RunWarning {
            code: "file_write_failed".to_owned(),
            message: "unmasked-secret-value".to_owned(),
            sessions: Vec::new(),
            folder: None,
            path: Some("/tmp/unmasked-secret-value.warc".to_owned()),
            details: None,
        };
        assert!(!super::append_ended_warning(&connection, &warning, &masks).unwrap());
        assert_eq!(
            super::warnings(&connection).unwrap(),
            Vec::<goodfetch_protocol::run::RunWarning>::new()
        );
        let raw_report: String = connection
            .prepare_cached("SELECT report FROM run")
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert!(!raw_report.contains("unmasked-secret-value"));
    }

    #[test]
    fn read_usage_from_connection_tolerates_missing_tables_and_reads_full_schema() {
        let dir = tempfile::tempdir().unwrap();
        let empty = crate::sqlite_store::File::new(&dir.path().join("empty.sqlite"), None)
            .connect(crate::sqlite_store::Access::Create)
            .unwrap();
        let usage = super::read_usage_from_connection(&empty, Vec::new()).unwrap();
        assert_eq!(usage, goodfetch_protocol::run::RunUsage::default());

        // Partial schema: `run` table exists without `uncapped` column or usage tables.
        let (partial, _) = ended_warning_db(dir.path());
        assert_eq!(
            super::read_usage_from_connection(&partial, Vec::new()).unwrap(),
            goodfetch_protocol::run::RunUsage::default()
        );

        let connection = crate::sqlite_store::File::new(&dir.path().join("full.sqlite"), None)
            .connect(crate::sqlite_store::Access::Create)
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE run (uncapped INTEGER NOT NULL) STRICT;
                INSERT INTO run (uncapped) VALUES (1);
                CREATE TABLE usage_totals (
                    usage_kind TEXT NOT NULL,
                    currency TEXT NOT NULL,
                    amount INTEGER NOT NULL,
                    PRIMARY KEY (usage_kind, currency)
                ) STRICT;
                CREATE TABLE usage_parts (
                    usage_kind TEXT NOT NULL,
                    part TEXT NOT NULL,
                    amount INTEGER NOT NULL,
                    PRIMARY KEY (usage_kind, part)
                ) STRICT;",
            )
            .unwrap();
        super::count(&connection, goodfetch_protocol::usage::REQUESTS, None, 7).unwrap();
        super::count(&connection, goodfetch_protocol::usage::CACHE_HITS, None, 2).unwrap();
        super::count(&connection, goodfetch_protocol::usage::MODEL_CALLS, None, 3).unwrap();
        super::count(
            &connection,
            goodfetch_protocol::usage::MODEL_TOKENS,
            None,
            450,
        )
        .unwrap();
        super::count(
            &connection,
            goodfetch_protocol::usage::BROWSER_TIME,
            None,
            1250,
        )
        .unwrap();
        super::count(
            &connection,
            goodfetch_protocol::usage::PROXY_BYTES,
            None,
            512,
        )
        .unwrap();
        super::count(
            &connection,
            goodfetch_protocol::usage::PROXY_BYTES,
            Some("usd"),
            15,
        )
        .unwrap();
        super::count(&connection, super::PAID_FETCH, Some("usd"), 4).unwrap();
        super::count(&connection, "custom_kind", None, 9).unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PROXY_BYTES,
            "residential",
            300,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PROXY_BYTES,
            "datacenter",
            212,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PLUGIN_CALLS,
            "acme.extract",
            5,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PLUGIN_TIME,
            "acme.extract",
            80,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PLUGIN_STREAM_BYTES,
            "api.example:443",
            1024,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PLUGIN_STREAM_TIME,
            "api.example:443",
            40,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PLUGIN_UNITS,
            "qty:acme.extract:pages",
            3,
        )
        .unwrap();
        super::count_part(
            &connection,
            goodfetch_protocol::usage::PLUGIN_UNITS,
            "price:acme.extract:usd:pages",
            12,
        )
        .unwrap();

        let offline = super::read_usage_from_connection(&connection, Vec::new()).unwrap();
        let live = super::usage(&connection, Vec::new()).unwrap();
        assert_eq!(offline, live);
        assert!(offline.uncapped);
        assert_eq!(offline.requests, 7);
        assert_eq!(offline.cache_hits, 2);
        assert_eq!(offline.model.counts.calls, 3);
        assert_eq!(offline.model.counts.tokens, 450);
        assert_eq!(offline.browser_time, std::time::Duration::from_millis(1250));
        assert_eq!(offline.proxy_bytes, 512);
        assert_eq!(offline.proxy_bytes_by_kind.len(), 2);
        assert_eq!(offline.proxy_bytes_by_kind[0].kind, "datacenter");
        assert_eq!(offline.proxy_bytes_by_kind[1].kind, "residential");
        assert_eq!(offline.plugins.len(), 1);
        assert_eq!(offline.plugin_streams.len(), 1);
        assert_eq!(offline.plugin_units.len(), 1);
        assert_eq!(offline.paid_fetches.len(), 1);
        assert_eq!(offline.other.len(), 1);
    }
}
