//! Reading and applying active learned rules at admission and re-keying
//! (ADR 0005, #2169): strips learned no-effect parameters and equivalent
//! forms from URL keys (from either the run file or in-memory `UnwrittenVisits`
//! caches), checks trap-path and cursor-pagination refusals, and records
//! merged URLs and ended crawl requests.

use std::collections::{BTreeSet, HashMap};

use goodfetch_protocol::foxhound::frontier::NotAddedReason;
use goodfetch_protocol::foxhound::report::EquivalentForm;
use rusqlite::{Connection, OptionalExtension as _};
use url::Url;

use super::evidence::pattern;
use super::{
    CURSOR_PAGINATION, EQUIVALENT_FORM, NO_EFFECT_PARAMETER, Parts, Subject, TRAP_PATH, name,
};
use crate::forms;
use crate::unwritten::{self, HeldRule, LearnedRules};

/// `key` under the rules that merge on its host and still hold: without
/// the parameters learned to have no effect, then in the spelling each
/// learned form keeps; and the rules that changed it. They are `held`'s,
/// memory's, when it holds them, and the run file's otherwise.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn without_learned(
    connection: &Connection,
    key: &Url,
    held: Option<&LearnedRules>,
) -> rusqlite::Result<(Url, Vec<i64>)> {
    match held {
        Some(held) => without_learned_by(&mut InMemory(held), key),
        None => without_learned_by(&mut OnRunFile(connection), key),
    }
}

/// The statement [`keep_held`] reads the rules with: each from an ID on,
/// with its host and whether a contradiction stopped it.
/// [`crate::admission_statements`] names it for a Run to prepare as it
/// starts.
pub(crate) const HELD: &str =
    "SELECT id, kind, host, path, parameter, form, contradiction IS NOT NULL
     FROM learned_rules WHERE id >= ?1 ORDER BY id";

/// Brings the rules `holding`, memory under its lock, holds up to those
/// the writer's connection `connection` holds, for an admission that
/// writes (#2169); answers the hosts whose URLs the rules that merge among
/// those that changed read, whose learned identities changed with them.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn keep_held(
    connection: &Connection,
    holding: &mut unwritten::Holding<'_>,
) -> rusqlite::Result<Vec<String>> {
    let changed = holding.keep_rules(connection, "learned_rules", |from| {
        connection
            .prepare_cached(HELD)?
            .query_map([from], |row| {
                Ok((
                    row.get(2)?,
                    HeldRule {
                        id: row.get(0)?,
                        kind: row.get::<_, String>(1)?.into(),
                        path: row.get::<_, String>(3)?.into(),
                        parameter: row.get::<_, String>(4)?.into(),
                        form: row.get::<_, String>(5)?.into(),
                        stopped: row.get(6)?,
                    },
                ))
            })?
            .collect()
    })?;
    let mut hosts = BTreeSet::new();
    for (host, rule) in changed {
        let subject = match &*rule.kind {
            NO_EFFECT_PARAMETER => Subject::Parameter(&rule.parameter),
            EQUIVALENT_FORM => match forms::FORMS
                .into_iter()
                .find(|form| forms::name(*form) == &*rule.form)
            {
                Some(form) => Subject::Form(form),
                None => continue,
            },
            _ => continue,
        };
        hosts.extend(subject.hosts(&host));
    }
    Ok(hosts.into_iter().collect())
}

/// The rules that merge on each host and still hold, read once per host
/// from the run file and then kept: for one event that re-keys a host's
/// visited identities, a rule learned or stopped, so each identity is
/// keyed in memory rather than by queries of its own.
pub(crate) struct Holding<'c> {
    connection: &'c Connection,
    hosts: HashMap<String, HostRules>,
}

/// The rules that merge on one host and still hold: its parameters with
/// no effect, in the order of their IDs, and its forms, by name.
struct HostRules {
    parameters: Vec<(i64, String)>,
    forms: Vec<(String, i64)>,
}

impl<'c> Holding<'c> {
    /// The rules of the run file `connection` holds, none read yet.
    pub(crate) fn of(connection: &'c Connection) -> Self {
        Self {
            connection,
            hosts: HashMap::new(),
        }
    }

    /// `key` under the rules that merge on its host and still hold, as
    /// [`without_learned`] keys it.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn without_learned(&mut self, key: &Url) -> rusqlite::Result<(Url, Vec<i64>)> {
        without_learned_by(self, key)
    }

    fn host(&mut self, host: &str) -> rusqlite::Result<&HostRules> {
        if !self.hosts.contains_key(host) {
            let parameters = no_effect_parameters(self.connection, host)?;
            let mut statement = self.connection.prepare_cached(
                "SELECT form, id FROM learned_rules WHERE kind = ?1 AND host = ?2 AND path = ''
                 AND parameter = '' AND contradiction IS NULL",
            )?;
            let forms = statement
                .query_map((EQUIVALENT_FORM, host), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            self.hosts
                .insert(host.to_owned(), HostRules { parameters, forms });
        }
        Ok(&self.hosts[host])
    }
}

/// The parameters learned to have no effect on a host, each with its rule,
/// in the order of their IDs.
type Parameters<'p> = dyn Iterator<Item = (i64, &'p str)> + 'p;

/// Where [`without_learned_by`] reads the rules that hold on a host.
trait Lookup {
    /// What `read` answers of the parameters learned to have no effect on
    /// `host`, each with its rule, in the order of their IDs.
    fn with_parameters<T>(
        &mut self,
        host: &str,
        read: impl FnOnce(&mut Parameters<'_>) -> T,
    ) -> rusqlite::Result<T>;

    /// The rule about `form` on `host`, while it holds.
    fn form(&mut self, host: &str, form: EquivalentForm) -> rusqlite::Result<Option<i64>>;
}

/// The rules as the run file holds them, read at each lookup.
struct OnRunFile<'c>(&'c Connection);

impl Lookup for OnRunFile<'_> {
    fn with_parameters<T>(
        &mut self,
        host: &str,
        read: impl FnOnce(&mut Parameters<'_>) -> T,
    ) -> rusqlite::Result<T> {
        let parameters = no_effect_parameters(self.0, host)?;
        Ok(read(
            &mut parameters
                .iter()
                .map(|(rule, parameter)| (*rule, parameter.as_str())),
        ))
    }

    fn form(&mut self, host: &str, form: EquivalentForm) -> rusqlite::Result<Option<i64>> {
        holding(self.0, host, Subject::Form(form))
    }
}

impl Lookup for Holding<'_> {
    fn with_parameters<T>(
        &mut self,
        host: &str,
        read: impl FnOnce(&mut Parameters<'_>) -> T,
    ) -> rusqlite::Result<T> {
        let parameters = &self.host(host)?.parameters;
        Ok(read(
            &mut parameters
                .iter()
                .map(|(rule, parameter)| (*rule, parameter.as_str())),
        ))
    }

    fn form(&mut self, host: &str, form: EquivalentForm) -> rusqlite::Result<Option<i64>> {
        let name = forms::name(form);
        Ok(self
            .host(host)?
            .forms
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, rule)| *rule))
    }
}

/// The rules memory holds (`unwritten`, #2169), filtered as the run file's
/// queries filter them.
struct InMemory<'r>(&'r LearnedRules);

impl Lookup for InMemory<'_> {
    fn with_parameters<T>(
        &mut self,
        host: &str,
        read: impl FnOnce(&mut Parameters<'_>) -> T,
    ) -> rusqlite::Result<T> {
        Ok(read(&mut self.0.on(host).iter().filter_map(|rule| {
            (&*rule.kind == NO_EFFECT_PARAMETER && !rule.stopped)
                .then_some((rule.id, &*rule.parameter))
        })))
    }

    fn form(&mut self, host: &str, form: EquivalentForm) -> rusqlite::Result<Option<i64>> {
        let name = forms::name(form);
        Ok(self
            .0
            .on(host)
            .iter()
            .find(|rule| {
                &*rule.kind == EQUIVALENT_FORM
                    && rule.path.is_empty()
                    && rule.parameter.is_empty()
                    && &*rule.form == name
                    && !rule.stopped
            })
            .map(|rule| rule.id))
    }
}

/// `key` under the rules `rules` holds, as [`without_learned`] keys it.
fn without_learned_by(rules: &mut impl Lookup, key: &Url) -> rusqlite::Result<(Url, Vec<i64>)> {
    let (mut merged, mut applied) = without_parameters(rules, key)?;
    for form in forms::FORMS {
        let Some(kept) = forms::kept(form, &merged) else {
            continue;
        };
        // A rule learned on the URL's own host still holds once a `www`
        // form took that host's `www.` away.
        let hosts = [forms::rule_host(form, &merged), forms::rule_host(form, key)];
        for host in hosts.iter().flatten() {
            if let Some(rule) = rules.form(host, form)? {
                applied.push(rule);
                merged = kept;
                break;
            }
        }
    }
    Ok((merged, applied))
}

/// The statement [`holding`] runs, which [`crate::admission_statements`]
/// names for a Run to prepare as it starts.
pub(crate) const HOLDING: &str =
    "SELECT id FROM learned_rules WHERE kind = ?1 AND host = ?2 AND path = ''
             AND parameter = ?3 AND form = ?4 AND contradiction IS NULL";

/// The ID of the rule about `subject` on `host`, while it holds: learned
/// and never contradicted.
fn holding(
    connection: &Connection,
    host: &str,
    subject: Subject<'_>,
) -> rusqlite::Result<Option<i64>> {
    let (kind, parameter, form) = subject.columns();
    connection
        .prepare_cached(HOLDING)?
        .query_row((kind, host, parameter, form), |row| row.get(0))
        .optional()
}

/// `key` without the parameters learned to have no effect on its host,
/// and the rules that took one away.
fn without_parameters(rules: &mut impl Lookup, key: &Url) -> rusqlite::Result<(Url, Vec<i64>)> {
    let parts = Parts::of(key);
    if parts.pairs.is_empty() {
        return Ok((key.clone(), Vec::new()));
    }
    let applied: Vec<(i64, String)> = rules.with_parameters(parts.host, |learned| {
        learned
            .filter(|(_, parameter)| parts.has(parameter))
            .map(|(rule, parameter)| (rule, parameter.to_owned()))
            .collect()
    })?;
    if applied.is_empty() {
        return Ok((key.clone(), Vec::new()));
    }
    let kept: Vec<&str> = parts
        .pairs
        .iter()
        .filter(|pair| !applied.iter().any(|(_, parameter)| name(pair) == parameter))
        .copied()
        .collect();
    let mut stripped = key.clone();
    if kept.is_empty() {
        stripped.set_query(None);
    } else {
        stripped.set_query(Some(&kept.join("&")));
    }
    Ok((
        stripped,
        applied.into_iter().map(|(rule, _)| rule).collect(),
    ))
}

/// The parameters learned to have no effect on `host` that still hold,
/// each with its rule, in the order of their IDs.
fn no_effect_parameters(
    connection: &Connection,
    host: &str,
) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement = connection.prepare_cached(
        "SELECT id, parameter FROM learned_rules
         WHERE kind = ?1 AND host = ?2 AND contradiction IS NULL",
    )?;
    Ok(by_id(
        statement
            .query_map((NO_EFFECT_PARAMETER, host), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    ))
}

/// `rules`, each an ID and its parameter, in the order of their IDs. The
/// queries that read them on every admission sort here rather than in
/// SQL: no index of `learned_rules` gives them in that order, so an
/// `ORDER BY id` started SQLite's sorter, and its 4 KiB buffer, for each.
fn by_id(mut rules: Vec<(i64, String)>) -> Vec<(i64, String)> {
    rules.sort_unstable_by_key(|(id, _)| *id);
    rules
}

/// The learned rule that refuses `key`, if one does, with its reason: a
/// trap closed over its path pattern refuses it with `trap_path`, and a
/// cursor learned for its listing refuses an offset URL as a `duplicate`.
/// None does, and none is read, when the Run's admissions do not learn
/// (`learning`, `frontier.learning`, #2169). The rules are `held`'s,
/// memory's, when it holds them, and the run file's otherwise.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn refuses(
    connection: &Connection,
    key: &Url,
    learning: bool,
    held: Option<&LearnedRules>,
) -> rusqlite::Result<Option<(NotAddedReason, i64)>> {
    if !learning {
        return Ok(None);
    }
    let parts = Parts::of(key);
    if let Some(held) = held {
        return Ok(refused_by(held.on(parts.host), &parts));
    }
    let trap = connection
        .prepare_cached("SELECT id FROM learned_rules WHERE kind = ?1 AND host = ?2 AND path = ?3")?
        .query_row(
            (TRAP_PATH, parts.host, pattern(parts.path).as_ref()),
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(rule) = trap {
        return Ok(Some((NotAddedReason::TrapPath, rule)));
    }
    if parts.pairs.is_empty() {
        return Ok(None);
    }
    let mut statement = connection.prepare_cached(
        "SELECT id, parameter FROM learned_rules
         WHERE kind = ?1 AND host = ?2 AND path = ?3",
    )?;
    let cursors = by_id(
        statement
            .query_map((CURSOR_PAGINATION, parts.host, parts.path), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(cursors
        .into_iter()
        .find(|(_, offset)| parts.has(offset))
        .map(|(rule, _)| (NotAddedReason::Duplicate, rule)))
}

/// The rule among `rules`, a host's in the order of their IDs, that
/// refuses the URL of `parts`, as [`refuses`] reads it from the file: a
/// trap on its path pattern, stopped or not, then the first cursor on its
/// path whose offset it has.
fn refused_by(rules: &[HeldRule], parts: &Parts<'_>) -> Option<(NotAddedReason, i64)> {
    let is_trap = |rule: &&HeldRule| &*rule.kind == TRAP_PATH;
    if rules.iter().any(|rule| is_trap(&rule)) {
        let path = pattern(parts.path);
        if let Some(rule) = rules
            .iter()
            .filter(is_trap)
            .find(|rule| *rule.path == *path)
        {
            return Some((NotAddedReason::TrapPath, rule.id));
        }
    }
    if parts.pairs.is_empty() {
        return None;
    }
    rules
        .iter()
        .find(|rule| {
            &*rule.kind == CURSOR_PAGINATION
                && &*rule.path == parts.path
                && parts.has(&rule.parameter)
        })
        .map(|rule| (NotAddedReason::Duplicate, rule.id))
}

/// Records that the rule `rule` merged or refused `url`; with `identity`,
/// the URL's own, when the rule made it a `duplicate` at admission, so no
/// crawl request holds it: the visited set then says whether the crawl
/// added it since.
///
/// # Errors
///
/// When the run file cannot be written.
pub(crate) fn merged(
    connection: &Connection,
    rule: i64,
    url: &str,
    identity: Option<&str>,
    merged_kept: Option<usize>,
) -> rusqlite::Result<()> {
    let inserted = connection
        .prepare_cached(
            "INSERT INTO learned_merges (rule, url, identity) VALUES (?1, ?2, ?3)
             ON CONFLICT DO NOTHING",
        )?
        .execute((rule, url, identity))?;
    if inserted > 0 {
        connection
            .prepare_cached(
                "INSERT INTO learned_merge_counts (rule, total) VALUES (?1, 1)
                 ON CONFLICT (rule) DO UPDATE SET total = learned_merge_counts.total + 1",
            )?
            .execute([rule])?;
        if let Some(cap) = merged_kept {
            if cap == 0 {
                connection
                    .prepare_cached("DELETE FROM learned_merges WHERE rule = ?1")?
                    .execute([rule])?;
            } else {
                let cap_i64 = i64::try_from(cap).unwrap_or(i64::MAX);
                connection
                    .prepare_cached(
                        "DELETE FROM learned_merges
                         WHERE rule = ?1
                           AND rowid NOT IN (
                               SELECT rowid FROM learned_merges WHERE rule = ?1 ORDER BY rowid DESC LIMIT ?2
                           )",
                    )?
                    .execute((rule, cap_i64))?;
            }
        }
    }
    Ok(())
}

/// Records that a merge under `rules`, each of which it relied on, ended
/// the pending crawl request `crawl_request`.
///
/// # Errors
///
/// When the run file cannot be written.
pub(crate) fn ended(
    connection: &Connection,
    rules: &BTreeSet<i64>,
    crawl_request: &str,
) -> rusqlite::Result<()> {
    let mut statement = connection.prepare_cached(
        "INSERT INTO rules_ended (crawl_request, rule) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
    )?;
    for rule in rules {
        statement.execute((crawl_request, rule))?;
    }
    Ok(())
}

/// The crawl requests that merges relying on the rule `rule` ended and
/// the crawl has not been given back, in the order of their IDs' text.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn ended_by(connection: &Connection, rule: i64) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection
        .prepare_cached("SELECT crawl_request FROM rules_ended WHERE rule = ?1 ORDER BY 1")?;
    statement
        .query_map([rule], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()
}

/// Records that the crawl made `crawl_request` pending again: no rule's
/// merge holds it ended any more.
///
/// # Errors
///
/// When the run file cannot be written.
pub(crate) fn given_back(connection: &Connection, crawl_request: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached("DELETE FROM rules_ended WHERE crawl_request = ?1")?
        .execute([crawl_request])?;
    Ok(())
}
