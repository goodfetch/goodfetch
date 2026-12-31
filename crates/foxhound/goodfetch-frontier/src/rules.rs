//! The Frontier's learned rules (ADR 0005; spec #581's thresholds): schema,
//! shared rule vocabulary, and re-exports across rule lookup ([`lookup`]),
//! admission-time offset/cursor learning ([`admission`]), fetched-page and
//! redirect evidence learning ([`evidence`]), and Run reporting ([`report`]).
//!
//! The rules read a URL by its key (`identity`'s fixed rules), so its query
//! pairs are already normalized and sorted by name. The run file keeps
//! the rules and their evidence (STYLE.md: the Frontier keeps its state in
//! the run file); within `run_state.memory.budget`, memory holds the rules
//! too (`unwritten`, #2169), so an admission's lookups read none.

mod admission;
pub(crate) mod evidence;
mod lookup;
mod report;

use goodfetch_engine::run_state::RunStateTables;
use goodfetch_protocol::foxhound::report::EquivalentForm;
use rusqlite::Connection;
use url::Url;

use crate::forms;

pub(crate) use admission::{OFFSET_SEEN, PAGED_OFFSETS, STREAK_ENDED, admitted};
pub(crate) use evidence::{Page, learn, learn_redirect};
pub(crate) use lookup::{
    HELD, HOLDING, Holding, ended, ended_by, given_back, keep_held, merged, refuses,
    without_learned,
};
pub(crate) use report::completeness_reasons;
pub use report::{learned_rules, learned_rules_with_totals};

/// The rules learned, each with the URLs it merged, a URL it made a
/// `duplicate` at admission with its identity, and the crawl requests each
/// merging rule's merges ended; and the evidence they are learned from: the
/// pages fetched with their signatures, by their query without each of their
/// parameters, the pairs those make, the signatures seen per host, each path
/// pattern's run of pages that brought nothing new, each path's integer
/// parameter values, and the first link an offset listing's pages gave under
/// each other parameter.
pub const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-frontier-rules",
    statements: &[
        "CREATE TABLE IF NOT EXISTS learned_rules (
            id INTEGER NOT NULL PRIMARY KEY,
            kind TEXT NOT NULL,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            form TEXT NOT NULL,
            evidence TEXT NOT NULL,
            contradiction TEXT,
            UNIQUE (kind, host, path, parameter, form)
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS learned_merge_counts (
            rule INTEGER NOT NULL PRIMARY KEY REFERENCES learned_rules (id),
            total INTEGER NOT NULL DEFAULT 0
        ) STRICT, WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS learned_merges (
            rule INTEGER NOT NULL REFERENCES learned_rules (id),
            url TEXT NOT NULL,
            identity TEXT,
            UNIQUE (rule, url)
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS rules_ended (
            crawl_request TEXT NOT NULL,
            rule INTEGER NOT NULL REFERENCES learned_rules (id),
            PRIMARY KEY (crawl_request, rule)
        ) STRICT, WITHOUT ROWID",
        "CREATE INDEX IF NOT EXISTS rules_ended_by_rule ON rules_ended (rule)",
        "CREATE TABLE IF NOT EXISTS rules_pages (
            crawl_request TEXT NOT NULL PRIMARY KEY,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            query TEXT NOT NULL,
            url TEXT NOT NULL,
            signature BLOB NOT NULL
        ) STRICT, WITHOUT ROWID",
        "CREATE INDEX IF NOT EXISTS rules_pages_by_query ON rules_pages (host, path, query)",
        "CREATE INDEX IF NOT EXISTS rules_pages_by_url ON rules_pages (url)",
        "CREATE TABLE IF NOT EXISTS rules_residues (
            crawl_request TEXT NOT NULL,
            parameter TEXT NOT NULL,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            residue TEXT NOT NULL,
            url TEXT NOT NULL,
            signature BLOB NOT NULL,
            PRIMARY KEY (crawl_request, parameter)
        ) STRICT, WITHOUT ROWID",
        "CREATE INDEX IF NOT EXISTS rules_residues_by_residue
            ON rules_residues (host, path, residue, parameter)",
        "CREATE TABLE IF NOT EXISTS rules_pairs (
            host TEXT NOT NULL,
            parameter TEXT NOT NULL,
            form TEXT NOT NULL,
            one TEXT NOT NULL,
            other TEXT NOT NULL,
            matching INTEGER NOT NULL,
            UNIQUE (host, parameter, form, one, other)
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS rules_canonicals (
            host TEXT NOT NULL,
            form TEXT NOT NULL,
            url TEXT NOT NULL,
            canonical TEXT NOT NULL,
            PRIMARY KEY (host, form, url)
        ) STRICT, WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS rules_signatures (
            host TEXT NOT NULL,
            signature BLOB NOT NULL,
            PRIMARY KEY (host, signature)
        ) STRICT, WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS rules_patterns (
            host TEXT NOT NULL,
            pattern TEXT NOT NULL,
            streak INTEGER NOT NULL,
            first TEXT,
            PRIMARY KEY (host, pattern)
        ) STRICT, WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS rules_offset_values (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            value INTEGER NOT NULL,
            url TEXT NOT NULL,
            PRIMARY KEY (host, path, parameter, value)
        ) STRICT, WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS rules_offsets (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            anchor INTEGER NOT NULL,
            step INTEGER NOT NULL,
            low INTEGER NOT NULL,
            high INTEGER NOT NULL,
            count INTEGER NOT NULL,
            paged INTEGER NOT NULL,
            PRIMARY KEY (host, path, parameter)
        ) STRICT, WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS rules_cursors (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            value TEXT NOT NULL,
            page TEXT NOT NULL,
            url TEXT NOT NULL,
            second_value TEXT,
            second_page TEXT,
            second_url TEXT,
            refuted INTEGER NOT NULL,
            PRIMARY KEY (host, path, parameter)
        ) STRICT, WITHOUT ROWID",
    ],
};

/// How many pairs of matching pages teach a parameter with no effect.
const MATCHING_PAIRS: i64 = 3;

/// How many pages in a row under a path pattern that bring nothing new
/// close it as a trap.
const TRAP_PAGES: i64 = 100;

/// How many values of a parameter, on one path, show its fixed step.
const OFFSET_VALUES: i64 = 3;

/// The smallest step of an offset: a page size; page numbers step by 1.
const OFFSET_STEP: i64 = 2;

/// How many pairs of matching pages in two forms teach that they are one.
const MATCHING_FORM_PAIRS: i64 = 2;

/// How many pages whose canonical differs from their URL only by a form
/// teach that form.
const CANONICAL_PAGES: i64 = 3;

// The kinds' names as the run file writes them: the protocol's, which
// [`learned_rules`] reads them back by, so a name that drifts from the
// protocol's fails to read rather than name another kind.
const NO_EFFECT_PARAMETER: &str = "no_effect_parameter";
const TRAP_PATH: &str = "trap_path";
const CURSOR_PAGINATION: &str = "cursor_pagination";
const EQUIVALENT_FORM: &str = "equivalent_form";

/// What a page or a redirect changed of the rules that merge URLs: a
/// parameter or a form learned, or one a contradicting pair stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// The rule `rule` was learned and merges from now on.
    Learned(Merging),
    /// The rule `rule` met a contradicting pair and merges no more.
    Contradicted(Merging),
}

/// A rule that merges URLs, and the hosts whose URLs it reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Merging {
    /// The rule's ID.
    pub(crate) rule: i64,
    /// The hosts: its own, and for a `www` form the `www.` host too.
    pub(crate) hosts: Vec<String>,
}

/// What a merging rule is about: a query parameter, or a form.
#[derive(Clone, Copy, Debug)]
enum Subject<'a> {
    Parameter(&'a str),
    Form(EquivalentForm),
}

impl Subject<'_> {
    /// Its kind, parameter and form, as the run file writes them.
    fn columns(self) -> (&'static str, String, &'static str) {
        match self {
            Self::Parameter(parameter) => (NO_EFFECT_PARAMETER, parameter.to_owned(), ""),
            Self::Form(form) => (EQUIVALENT_FORM, String::new(), forms::name(form)),
        }
    }

    /// How many matching pairs teach it.
    fn threshold(self) -> i64 {
        match self {
            Self::Parameter(_) => MATCHING_PAIRS,
            Self::Form(_) => MATCHING_FORM_PAIRS,
        }
    }

    /// What two URLs differ by, in its evidence.
    fn difference(self) -> String {
        match self {
            Self::Parameter(parameter) => format!("`{parameter}`"),
            Self::Form(form) => described(form).to_owned(),
        }
    }

    /// The hosts its rule on `host` reads.
    fn hosts(self, host: &str) -> Vec<String> {
        match self {
            Self::Form(EquivalentForm::Www) => vec![host.to_owned(), format!("www.{host}")],
            _ => vec![host.to_owned()],
        }
    }
}

/// Where the rule about a parameter or a form stands on a host, which says
/// what evidence it still takes (ADR 0005's note of 2026-11-10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    /// Not learned, and no pair of its pages differed: it takes every
    /// pair, up to the threshold that teaches it.
    Undecided,
    /// Learned and never contradicted: a matching pair changes nothing, so
    /// it takes only a differing one, which stops it.
    Learned,
    /// Refused, a pair of its pages having differed before it was learned,
    /// or stopped: no evidence changes it, so it takes none (ADR 0120's
    /// note of 2026-10-24).
    Settled,
}

impl Standing {
    /// Whether it takes a pair of pages, `matching` or differing.
    fn takes(self, matching: bool) -> bool {
        match self {
            Self::Undecided => true,
            Self::Learned => !matching,
            Self::Settled => false,
        }
    }
}

/// A form, as evidence names it.
fn described(form: EquivalentForm) -> &'static str {
    match form {
        EquivalentForm::Www => "`www.`",
        EquivalentForm::Scheme => "the scheme",
        EquivalentForm::TrailingSlash => "a trailing slash",
        EquivalentForm::IndexHtml => "`index.html`",
        EquivalentForm::IndexPhp => "`index.php`",
    }
}

/// The parts of a URL's key the rules read.
struct Parts<'a> {
    host: &'a str,
    path: &'a str,
    /// Its query pairs, as its key sorts them.
    pairs: Vec<&'a str>,
}

impl<'a> Parts<'a> {
    fn of(key: &'a Url) -> Self {
        Self {
            host: key.host_str().unwrap_or_default(),
            path: key.path(),
            pairs: key
                .query()
                .map(|query| query.split('&').filter(|pair| !pair.is_empty()).collect())
                .unwrap_or_default(),
        }
    }

    /// The names of its query parameters, each once, in order.
    fn names(&self) -> Vec<&'a str> {
        let mut names: Vec<&str> = self.pairs.iter().map(|pair| name(pair)).collect();
        names.dedup();
        names
    }

    /// Its query without the pairs of `parameter`; all of it for `None`.
    fn query_without(&self, parameter: Option<&str>) -> String {
        self.pairs
            .iter()
            .filter(|pair| Some(name(pair)) != parameter)
            .copied()
            .collect::<Vec<_>>()
            .join("&")
    }

    fn has(&self, parameter: &str) -> bool {
        self.pairs.iter().any(|pair| name(pair) == parameter)
    }
}

/// The name of a query pair: what precedes its first `=`.
fn name(pair: &str) -> &str {
    pair.split_once('=').map_or(pair, |(name, _)| name)
}

/// The value of a query pair: what follows its first `=`.
fn value(pair: &str) -> &str {
    pair.split_once('=').map_or("", |(_, value)| value)
}

/// Columns describing a rule to record in `learned_rules`.
#[derive(Clone, Copy)]
struct RuleSpec<'a> {
    kind: &'a str,
    host: &'a str,
    path: &'a str,
    parameter: &'a str,
    form: &'a str,
    evidence: &'a str,
}

/// Adds `rule` unless it is learned already.
fn learn_rule(connection: &Connection, rule: RuleSpec<'_>) -> rusqlite::Result<Option<i64>> {
    let RuleSpec {
        kind,
        host,
        path,
        parameter,
        form,
        evidence,
    } = rule;
    let added = connection
        .prepare_cached(
            "INSERT INTO learned_rules (kind, host, path, parameter, form, evidence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
        )?
        .execute((kind, host, path, parameter, form, evidence))?;
    Ok((added == 1).then(|| connection.last_insert_rowid()))
}

#[cfg(test)]
mod tests;
