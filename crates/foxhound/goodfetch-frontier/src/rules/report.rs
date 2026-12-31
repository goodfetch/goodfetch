//! Reporting and Completeness reasons for learned rules (ADRs 0005, 0102 and
//! 0139): reads `learned_rules` with their merged URLs and optional totals,
//! and produces `unverified` Completeness reasons for learned traps, cursors,
//! offset-only listings, and contradicted rules whose merges were not
//! recovered.

use goodfetch_engine::runs::CompletenessReason;
use goodfetch_protocol::foxhound::report::{
    CURSOR_PAGINATION as CURSOR_PAGINATION_REASON, EquivalentForm, LEARNED_RULE_STOPPED,
    LearnedRule, LearnedRuleKind, OFFSET_PAGINATION, TRAP_PATH as TRAP_PATH_REASON,
};
use goodfetch_protocol::run::{AxisReason, Completeness};
use rusqlite::Connection;

use super::{CURSOR_PAGINATION, TRAP_PATH, described};

/// The rules the run file `connection` holds, in the order they were
/// learned, each with the URLs it merged in the order met.
///
/// # Errors
///
/// When the run file cannot be read.
pub fn learned_rules(connection: &Connection) -> rusqlite::Result<Vec<LearnedRule>> {
    learned_rules_with_totals(connection, false)
}

/// The rules the run file `connection` holds, in the order they were
/// learned, each with the URLs it merged in the order met, and when
/// `include_total` is true (a Continuous crawl, ADR 0139), its
/// `merged_total` count beside the bounded `merged` list.
///
/// # Errors
///
/// When the run file cannot be read.
pub fn learned_rules_with_totals(
    connection: &Connection,
    include_total: bool,
) -> rusqlite::Result<Vec<LearnedRule>> {
    let mut statement = connection.prepare_cached(
        "SELECT r.id, r.kind, r.host, r.path, r.parameter, r.form, r.evidence, r.contradiction,
                coalesce(c.total, 0)
         FROM learned_rules r
         LEFT JOIN learned_merge_counts c ON c.rule = r.id
         ORDER BY r.id",
    )?;
    let rules = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut merges = connection
        .prepare_cached("SELECT url FROM learned_merges WHERE rule = ?1 ORDER BY rowid")?;
    let mut learned = Vec::with_capacity(rules.len());
    for (id, kind, host, path, parameter, form, evidence, contradiction, merged_total) in rules {
        let kind = kind_named(&kind)?;
        let form = (!form.is_empty()).then(|| form_named(&form)).transpose()?;
        let urls = merges
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let total = u64::try_from(merged_total)
            .unwrap_or(0)
            .max(u64::try_from(urls.len()).unwrap_or(u64::MAX));
        learned.push(LearnedRule {
            kind,
            host,
            path: (!path.is_empty()).then_some(path),
            parameter: (!parameter.is_empty()).then_some(parameter),
            form,
            evidence,
            contradiction,
            merged: urls,
            merged_total: include_total.then_some(total),
        });
    }
    Ok(learned)
}

/// The kind of learned rule the run file names `name`, as the protocol
/// spells it.
///
/// # Errors
///
/// A conversion failure for a name the protocol does not have: a row the
/// run file should not hold is never read as another kind.
fn kind_named(name: &str) -> rusqlite::Result<LearnedRuleKind> {
    serde_json::from_value(serde_json::Value::from(name)).map_err(|error| unread(1, error))
}

/// The equivalent form the run file names `name`, as the protocol spells
/// it.
///
/// # Errors
///
/// A conversion failure for a name the protocol does not have.
fn form_named(name: &str) -> rusqlite::Result<EquivalentForm> {
    serde_json::from_value(serde_json::Value::from(name)).map_err(|error| unread(5, error))
}

/// The failure to read column `column` of a learned rule, whose name
/// `error` says the protocol does not have.
fn unread(column: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error))
}

/// Why the learned rules leave a finished crawl `unverified`: the URLs
/// learned traps refused, the offset URLs learned cursors refused, the
/// listings paged only by an offset, and what each rule a contradicting
/// pair stopped had merged that the crawl did not get back, each a reason
/// with its count. `visited` says whether the visited set holds an
/// identity: a URL a stopped rule refused as a `duplicate` is got back
/// once the crawl added it.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn completeness_reasons(
    connection: &Connection,
    visited: impl Fn(&str) -> rusqlite::Result<bool>,
) -> rusqlite::Result<Vec<CompletenessReason>> {
    let refused_by = |kind: &str| -> rusqlite::Result<i64> {
        connection
            .prepare_cached(
                "SELECT count(*) FROM learned_merges
                 JOIN learned_rules ON learned_rules.id = learned_merges.rule
                 WHERE learned_rules.kind = ?1",
            )
            .and_then(|mut cached| cached.query_row([kind], |row| row.get(0)))
    };
    let refused = refused_by(TRAP_PATH)?;
    let by_cursor = refused_by(CURSOR_PAGINATION)?;
    let offset_only: i64 = connection
        .prepare_cached(
            "SELECT count(*) FROM rules_offsets AS offsets WHERE paged = 1 AND NOT EXISTS
             (SELECT 1 FROM learned_rules WHERE kind = ?1 AND host = offsets.host
                 AND path = offsets.path AND parameter = offsets.parameter)",
        )
        .and_then(|mut cached| cached.query_row([CURSOR_PAGINATION], |row| row.get(0)))?;
    let mut reasons = Vec::new();
    if refused > 0 {
        let urls = if refused == 1 { "URL" } else { "URLs" };
        let traps = if refused == 1 {
            "A learned trap"
        } else {
            "Learned traps"
        };
        reasons.push(unverified(
            TRAP_PATH_REASON,
            format!("{traps} refused {refused} {urls} the crawl would otherwise have admitted."),
            refused,
        ));
    }
    if by_cursor > 0 {
        let message = if by_cursor == 1 {
            "A learned cursor refused 1 offset URL of a listing the crawl pages by its cursor instead."
                .to_owned()
        } else {
            format!(
                "Learned cursors refused {by_cursor} offset URLs of listings the crawl pages by their cursor instead."
            )
        };
        reasons.push(unverified(CURSOR_PAGINATION_REASON, message, by_cursor));
    }
    if offset_only > 0 {
        let (listings, it) = if offset_only == 1 {
            ("listing was", "it")
        } else {
            ("listings were", "them")
        };
        reasons.push(unverified(
            OFFSET_PAGINATION,
            format!(
                "{offset_only} {listings} paged only by an offset parameter, so a row that moved while the crawl paged {it} may be missed."
            ),
            offset_only,
        ));
    }
    reasons.extend(stopped_reasons(connection, visited)?);
    Ok(reasons)
}

/// A reason for each rule a contradicting pair stopped that had merged
/// URLs the crawl did not get back: the requests its merges ended that
/// are not pending again, and the URLs it refused as a `duplicate` whose
/// identity `visited` does not hold.
fn stopped_reasons(
    connection: &Connection,
    visited: impl Fn(&str) -> rusqlite::Result<bool>,
) -> rusqlite::Result<Vec<CompletenessReason>> {
    let mut statement = connection.prepare_cached(
        "SELECT id, host, parameter, form FROM learned_rules
         WHERE contradiction IS NOT NULL ORDER BY id",
    )?;
    let stopped = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut reasons = Vec::new();
    for (rule, host, parameter, form) in stopped {
        let mut lost: i64 = connection
            .prepare_cached("SELECT count(*) FROM rules_ended WHERE rule = ?1")?
            .query_row([rule], |row| row.get(0))?;
        let mut refused = connection.prepare_cached(
            "SELECT identity FROM learned_merges WHERE rule = ?1 AND identity IS NOT NULL",
        )?;
        let identities = refused
            .query_map([rule], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for identity in identities {
            if !visited(&identity)? {
                lost += 1;
            }
        }
        if lost == 0 {
            continue;
        }
        let about = if form.is_empty() {
            format!("`{parameter}`")
        } else {
            described(form_named(&form)?).to_owned()
        };
        let urls = if lost == 1 { "URL" } else { "URLs" };
        reasons.push(unverified(
            LEARNED_RULE_STOPPED,
            format!(
                "A contradicting pair stopped the learned rule about {about} on {host}, which had merged {lost} {urls} the crawl did not get back."
            ),
            lost,
        ));
    }
    Ok(reasons)
}

fn unverified(code: &str, message: String, count: i64) -> CompletenessReason {
    CompletenessReason {
        completeness: Completeness::Unverified,
        reason: AxisReason {
            code: code.to_owned(),
            message,
            count: Some(u64::try_from(count).unwrap_or(0)),
            call_id: None,
        },
    }
}
