//! A crawl request's identity (ADRs 0005, 0093 and 0120): its method, its
//! URL's key and its body's hash, or the `key` the program declared, which
//! replaces them. The key is made from the URL as parsed by the fixed rules
//! RFC 3986 calls safe, while the request is still fetched at its own URL.
//! The Frontier's visited set keeps each identity it admitted, with the
//! crawl request it was admitted for, in the run file, so its duplicate
//! check holds nothing in memory (STYLE.md); a redirect that reaches an
//! identity admitted for another request ends that request `skipped` with
//! `duplicate`, and a redirect's final URL joins the set under its key.
//! Beside its own identity, a request has a learned one, its URL's key
//! without the parameters the learned rules found to have no effect on its
//! host; a request whose learned identity meets a visited one's is a
//! `duplicate` the rules merged.

use std::borrow::Cow;
use std::ops::Range;

use data_encoding::HEXLOWER;
use goodfetch_engine::egress::{Judgment, Policy, Request, RequestKind, judge};
use goodfetch_engine::run_state::RunStateTables;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use rusqlite::{Connection, OptionalExtension as _};
use sha2::{Digest as _, Sha256};
use url::{Position, Url};

use crate::rules;
use crate::scope::{Narrowing, Scope};
use crate::staged::StagedVisits;
use crate::unwritten::{Holding, LearnedRules, Lookup, UnwrittenVisits};

/// The Frontier's visited set: each identity admitted, with the ID of the
/// crawl request it was admitted for, or that reached it by a redirect;
/// and, beside it, each identity a visited one has once the parameters
/// learned to have no effect are taken from its URL, with the rule that
/// took the last one away and the crawl request.
pub const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-frontier-visited",
    statements: &[
        "CREATE TABLE IF NOT EXISTS visited (
            identity TEXT NOT NULL PRIMARY KEY,
            crawl_request TEXT NOT NULL,
            last_seen_at INTEGER
        ) STRICT, WITHOUT ROWID",
        "CREATE INDEX IF NOT EXISTS visited_by_last_seen
            ON visited (last_seen_at) WHERE last_seen_at IS NOT NULL",
        "CREATE TABLE IF NOT EXISTS learned_identities (
            identity TEXT NOT NULL PRIMARY KEY,
            rule INTEGER NOT NULL,
            crawl_request TEXT NOT NULL
        ) STRICT, WITHOUT ROWID",
    ],
};

/// A request's identities: the one its fixed rules make, and the one it
/// has once the parameters learned to have no effect on its host are taken
/// from its URL, with the rules that took them, when any did.
#[derive(Clone, Debug)]
pub(crate) struct Identities<'a> {
    plain: Cow<'a, str>,
    learned: Option<(String, Vec<i64>)>,
    /// Whether the Run learns (`frontier.learning`): when it does not, no
    /// learned rule is read for it and no learned identity is looked up
    /// (#2169).
    learning: bool,
}

/// The identity a request's fixed rules make, with what its learned one is
/// made from (#2244): made once, from the request alone, on its page's
/// task, so the part of admission that holds the learned rules only puts
/// the key they leave in place of its own.
#[derive(Clone, Debug)]
pub(crate) struct Fixed {
    plain: String,
    /// Where its URL's key sits in `plain`, which the learned rules
    /// replace; none for a declared key, which has no learned identity,
    /// since a program's own canonicalization always wins.
    key: Option<Range<usize>>,
    keeps_fragment: bool,
}

impl Fixed {
    /// The fixed identity of a request whose URL's key is `key`, declared
    /// so.
    pub(crate) fn of(key: &Key, declared: Declared<'_>) -> Self {
        let (plain, at) = identity_of_key(&key.text, declared);
        Self {
            plain,
            key: at,
            keeps_fragment: declared.keeps_fragment,
        }
    }

    /// The identity its fixed rules make, which the visited set keys.
    pub(crate) fn plain(&self) -> &str {
        &self.plain
    }

    /// The identity with the key of `merged`, its URL's key as the learned
    /// rules leave it, in place of its own; none for a declared key.
    fn learned(&self, merged: &Url) -> Option<String> {
        let at = self.key.as_ref()?;
        let key = key_text(merged, self.keeps_fragment);
        let mut learned = String::with_capacity(self.plain.len() - at.len() + key.len());
        learned.push_str(&self.plain[..at.start]);
        learned.push_str(&key);
        learned.push_str(&self.plain[at.end..]);
        Some(learned)
    }
}

/// Whether the Frontier saw a request's identities before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    /// Never.
    New,
    /// Its own identity, for the crawl request named.
    Visited(String),
    /// Its identity under learned rules, for the crawl request named: the
    /// rules merged it.
    Merged {
        /// The rules that merged it.
        rules: Vec<i64>,
        /// The crawl request it merged into.
        crawl_request: String,
    },
}

/// A URL's key, made once for everything that reads it: as text, the
/// identity's part, and as a URL, which the learned rules read.
#[derive(Clone, Debug)]
pub(crate) struct Key {
    text: String,
    url: Url,
}

impl Key {
    /// The key of `url`, as parsed, its fragment kept when
    /// `keeps_fragment` is on.
    pub(crate) fn of(url: &Url, keeps_fragment: bool) -> Self {
        let text = key_text(url, keeps_fragment);
        let url = Url::parse(&text).expect("invariant: a URL's key is a URL");
        Self { text, url }
    }

    /// The key, as a URL.
    pub(crate) fn url(&self) -> &Url {
        &self.url
    }
}

/// The identities of a request whose URL's key is `key`, declared so: a
/// declared key has no learned one, since a program's own canonicalization
/// always wins.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn identities(
    connection: &Connection,
    key: &Key,
    declared: Declared<'_>,
) -> rusqlite::Result<Identities<'static>> {
    let fixed = Fixed::of(key, declared);
    let learned = learned_of(connection, key, &fixed, None)?;
    Ok(Identities {
        plain: Cow::Owned(fixed.plain),
        learned,
        learning: true,
    })
}

/// The identities of a request whose URL's key is `key` and whose fixed
/// identity is `fixed`, under the learned rules as the run file
/// `connection` holds them now, or as memory, `holding`, holds them, while
/// it does (#2169): the rules are the Run's state, which a rule learned or
/// stopped changes, so a request keyed before either has the learned
/// identity of the moment it is admitted (#2244). A read of the file's
/// while memory holds the visits counts in `F3.state_reads`.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn under_rules<'a>(
    connection: &Connection,
    key: &Key,
    fixed: &'a Fixed,
    holding: Option<&Holding<'_>>,
) -> rusqlite::Result<Identities<'a>> {
    let held = holding.and_then(Holding::rules);
    if held.is_none()
        && let Some(holding) = holding
    {
        holding.reads_state();
    }
    Ok(Identities {
        plain: Cow::Borrowed(&fixed.plain),
        learned: learned_of(connection, key, fixed, held)?,
        learning: true,
    })
}

/// The identities of a request whose fixed identity is `fixed` in a Run
/// that does not learn (`frontier.learning: false`): its fixed one alone,
/// read from nothing, since no learned rule applies (ADR 0138).
pub(crate) fn fixed_only(fixed: &Fixed) -> Identities<'_> {
    Identities {
        plain: Cow::Borrowed(&fixed.plain),
        learned: None,
        learning: false,
    }
}

/// The learned identity of a request whose URL's key is `key` and whose
/// fixed identity is `fixed`, with the rules that changed it, when the
/// learned rules of the run file `connection` holds, or memory's, `held`,
/// change it.
fn learned_of(
    connection: &Connection,
    key: &Key,
    fixed: &Fixed,
    held: Option<&LearnedRules>,
) -> rusqlite::Result<Option<(String, Vec<i64>)>> {
    if fixed.key.is_none() {
        return Ok(None);
    }
    let (merged, rules) = rules::without_learned(connection, &key.url, held)?;
    if rules.is_empty() {
        return Ok(None);
    }
    Ok(fixed.learned(&merged).map(|learned| (learned, rules)))
}

impl<'a> Identities<'a> {
    /// The identities an attempt's staged admission visited: `plain`, and
    /// `learned` with the rule that took its last parameter away, in a Run
    /// that learns when `learning`.
    pub(crate) fn staged(plain: &'a str, learned: Option<(&str, i64)>, learning: bool) -> Self {
        Self {
            plain: Cow::Borrowed(plain),
            learned: learned.map(|(learned, rule)| (learned.to_owned(), vec![rule])),
            learning,
        }
    }

    /// The identity its fixed rules make.
    pub(crate) fn plain(&self) -> &str {
        &self.plain
    }

    /// Its learned identity, with the rule that took the last parameter
    /// away, when the learned rules changed it.
    pub(crate) fn learned(&self) -> Option<(&str, i64)> {
        self.learned
            .as_ref()
            .and_then(|(learned, rules)| Some((learned.as_str(), *rules.last()?)))
    }
}

/// Whether the visited set holds `identities`, or `staged`, what an
/// attempt's staged admissions visited, its earlier calls' and this
/// call's own, which memory never holds (#2681), or `held`, the visits a
/// batching writer has not committed (#2168), does: its own identity, or,
/// in a Run that learns, its learned one as visited or as a visited one's
/// learned identity.
///
/// # Errors
///
/// When the run file cannot be read.
pub(crate) fn seen(
    connection: &Connection,
    identities: &Identities<'_>,
    staged: Option<StagedVisits<'_>>,
    held: Option<&Holding<'_>>,
) -> rusqlite::Result<Seen> {
    // Memory first: a hit there reads nothing, nor a miss while it holds
    // every visit the file holds (#2169). Memory never holds what a staging
    // visits, so its visits are read after it, its own call's too (#2681).
    let visitor = |identity: &str| -> rusqlite::Result<Option<String>> {
        let read = || visitor(connection, identity);
        let read = held.map_or_else(read, |held| held.visitor_or(identity, read))?;
        Ok(read.or_else(|| {
            staged
                .and_then(|staged| staged.visitor(identity))
                .map(str::to_owned)
        }))
    };
    if let Some(visitor) = visitor(&identities.plain)? {
        return Ok(Seen::Visited(visitor));
    }
    if !identities.learning {
        return Ok(Seen::New);
    }
    let (probe, rules) = match &identities.learned {
        Some((learned, rules)) => {
            if let Some(visitor) = visitor(learned)? {
                return Ok(Seen::Merged {
                    rules: rules.clone(),
                    crawl_request: visitor,
                });
            }
            (learned.as_str(), Some(rules))
        }
        None => (&*identities.plain, None),
    };
    // Memory first again: it answers while it holds the learned
    // identities as the writer last changed them (#2169).
    let read = || {
        connection
            .prepare_cached(LEARNED)?
            .query_row([probe], |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)))
            .optional()
    };
    let learned = held
        .map_or_else(read, |held| held.learned_or(probe, read))?
        .or_else(|| {
            staged
                .and_then(|staged| staged.learned(probe))
                .map(|(rule, crawl_request)| (rule, crawl_request.to_owned()))
        })
        .or_else(|| {
            held.and_then(|held| held.learned(probe))
                .map(|(rule, crawl_request)| (rule, crawl_request.to_owned()))
        });
    Ok(match learned {
        Some((rule, crawl_request)) => {
            // The rules on either side merged it: its own, and the one
            // that gave the visited request its learned identity.
            let mut rules = rules.cloned().unwrap_or_default();
            if !rules.contains(&rule) {
                rules.push(rule);
            }
            Seen::Merged {
                rules,
                crawl_request,
            }
        }
        None => Seen::New,
    })
}

/// Adds `identities` to the visited set for `crawl_request`.
///
/// # Errors
///
/// When the run file cannot be written.
pub(crate) fn visit_all(
    connection: &Connection,
    identities: &Identities<'_>,
    crawl_request: &str,
) -> rusqlite::Result<()> {
    visit(connection, &identities.plain, crawl_request)?;
    if let Some((learned, rules)) = &identities.learned {
        learn_identity(connection, learned, rules[rules.len() - 1], crawl_request)?;
    }
    Ok(())
}

fn learn_identity(
    connection: &Connection,
    identity: &str,
    rule: i64,
    crawl_request: &str,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO learned_identities (identity, rule, crawl_request) VALUES (?1, ?2, ?3)
             ON CONFLICT (identity) DO NOTHING",
        )?
        .execute((identity, rule, crawl_request))?;
    Ok(())
}

/// How a declared key's identity begins.
const DECLARED: &str = "key:";

/// The canonical visited-set identity for `url` and `declared` (ADR 0005 and
/// ADR 0120): uses `Key::of` + `Fixed::of` so Partition handoff and `runs
/// adopt` match the Frontier's own deduplication key (fragments, POST body
/// SHA-256, and declared `key:` included).
#[must_use]
pub fn canonical_identity(url: &Url, declared: Declared<'_>) -> String {
    let key = Key::of(url, declared.keeps_fragment);
    Fixed::of(&key, declared).plain
}

/// Extracts the user-declared Frontier `key` from a stored `visited.identity`,
/// if that identity came from a declared key rather than URL canonicalization.
#[must_use]
pub fn declared_key_of(identity: &str) -> Option<&str> {
    identity.strip_prefix(DECLARED)
}

/// `url`'s key, as a URL, without its fragment.
pub(crate) fn keyed(url: &Url) -> Url {
    Key::of(url, false).url
}

/// `url`'s key as [`url_key`] makes it, followed by its fragment when
/// `keeps_fragment` is on and it has one (ADR 0120): a Label keeping
/// fragments makes one request per fragment.
fn key_text(url: &Url, keeps_fragment: bool) -> String {
    let mut key = url_key(url);
    if keeps_fragment && let Some(fragment) = url.fragment() {
        key.push('#');
        key.push_str(fragment);
    }
    key
}

/// How a crawl request is sent beside its URL, and the key a program may
/// declare in place of its identity.
#[derive(Clone, Copy, Debug)]
pub struct Declared<'a> {
    /// The method it is sent with.
    pub method: &'a HttpMethod,
    /// The body it is sent with, if any.
    pub body: Option<&'a [u8]>,
    /// The identity the program declared, if any, which replaces its
    /// method, its URL's key and its body's hash.
    pub key: Option<&'a str>,
    /// Whether its URL's key keeps the fragment, as its Label's
    /// `crawl.keep_url_fragment` says (ADR 0120).
    pub keeps_fragment: bool,
}

/// Where a redirect hop leads a crawl request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hop {
    /// It leaves the crawl's scope: the request ends `skipped` with
    /// `out_of_scope`, and its handler does not run.
    OutOfScope,
    /// It is followed: its key is the request's own, or no other request's.
    Follow,
    /// Its key was admitted for another request: the request ends
    /// `skipped` with `duplicate`, and its handler does not run.
    Duplicate,
    /// Its host is one the Run's domain policy refuses: the request ends
    /// `skipped` with `domain_policy`, and its handler does not run.
    DomainPolicy,
}

/// The identity of a request whose URL's key is `key`, declared so: the
/// declared key, kept apart from every identity the Frontier makes (no
/// method has a `:`), or its method, its URL's key and, for a body that is
/// not empty, its SHA-256 in hexadecimal, separated by spaces, which
/// neither a method nor a serialized URL holds; and where `key` sits in
/// it, nowhere for a declared key.
fn identity_of_key(key: &str, declared: Declared<'_>) -> (String, Option<Range<usize>>) {
    if let Some(declared_key) = declared.key {
        return (format!("{DECLARED}{declared_key}"), None);
    }
    let mut identity = format!("{} ", declared.method);
    let start = identity.len();
    identity.push_str(key);
    let at = start..identity.len();
    if let Some(body) = declared.body.filter(|body| !body.is_empty()) {
        identity.push(' ');
        identity.push_str(&HEXLOWER.encode(&Sha256::digest(body)));
    }
    (identity, Some(at))
}

/// The statement [`seen`] reads a learned identity with, which
/// [`crate::admission_statements`] names for a Run to prepare as it starts.
pub(crate) const LEARNED: &str =
    "SELECT rule, crawl_request FROM learned_identities WHERE identity = ?1";

/// The statement [`visitor`] runs, which [`crate::admission_statements`]
/// names for a Run to prepare as it starts.
pub(crate) const VISITOR: &str = "SELECT crawl_request FROM visited WHERE identity = ?1";

/// The crawl request `identity` was admitted for, or reached by a
/// redirect; `None` while the visited set lacks it.
pub(crate) fn visitor(connection: &Connection, identity: &str) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached(VISITOR)?
        .query_row([identity], |row| row.get(0))
        .optional()
}

/// Reads from the visited set on `connection`, a reader's, in one
/// transaction, each identity `lookup`, a links batch's, reads, and keeps
/// their answers in `unwritten` for the batch's job (#2169).
///
/// # Errors
///
/// When the run file cannot be read.
pub fn read_lookup(
    connection: &Connection,
    unwritten: &UnwrittenVisits,
    lookup: &Lookup,
) -> rusqlite::Result<()> {
    unwritten.read_lookup(lookup, |identity| visitor(connection, identity))
}

/// Adds `identity` to the visited set for `crawl_request`, unless it is
/// there already.
pub(crate) fn visit(
    connection: &Connection,
    identity: &str,
    crawl_request: &str,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)
             ON CONFLICT (identity) DO NOTHING",
        )?
        .execute((identity, crawl_request))?;
    Ok(())
}

/// Creates secondary lookup indexes used only when `crawl.continuous.forget_after`
/// is enabled, keeping batch crawls and non-forgetting Continuous crawls free of
/// extra index writes (ADR 0139, ADR 0140).
///
/// # Errors
///
/// When the run file cannot be written.
pub fn ensure_forget_indexes(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS visited_by_crawl_request ON visited (crawl_request);
         CREATE INDEX IF NOT EXISTS learned_identities_by_crawl_request ON learned_identities (crawl_request);",
    )
}

/// Stamps `last_seen_at = seen_at_ms` on every `visited` row belonging to
/// `crawl_request` (used by Continuous crawls under `crawl.continuous.forget_after`,
/// ADR 0139).
///
/// # Errors
///
/// When the run file cannot be written.
pub fn touch_visited(
    connection: &Connection,
    crawl_request: &str,
    seen_at_ms: u64,
) -> rusqlite::Result<()> {
    let seen_at = i64::try_from(seen_at_ms).unwrap_or(i64::MAX);
    connection
        .prepare_cached("UPDATE visited SET last_seen_at = ?1 WHERE crawl_request = ?2")?
        .execute((seen_at, crawl_request))?;
    Ok(())
}

/// Stamps `last_seen_at = seen_at_ms` on any `visited` row whose
/// `last_seen_at IS NULL`, so identities admitted before the first stamp
/// participate in `crawl.continuous.forget_after` (ADR 0139).
///
/// # Errors
///
/// When the run file cannot be written.
pub fn stamp_unseen_visited(connection: &Connection, seen_at_ms: u64) -> rusqlite::Result<()> {
    let seen_at = i64::try_from(seen_at_ms).unwrap_or(i64::MAX);
    connection
        .prepare_cached("UPDATE visited SET last_seen_at = ?1 WHERE last_seen_at IS NULL")?
        .execute([seen_at])?;
    Ok(())
}

/// Forgets every visited identity whose `last_seen_at` is at or before
/// `cutoff_ms`, removing its rows from `visited`, `learned_identities` and
/// `revisits` (ADR 0139).
///
/// Returns `(identity, crawl_request)` pairs removed so in-memory caches
/// (`UnwrittenVisits`, `RevisitTracker`) can evict them too.
///
/// # Errors
///
/// When the run file cannot be read or written.
pub fn forget_stale(
    connection: &Connection,
    cutoff_ms: u64,
) -> rusqlite::Result<Vec<(String, String)>> {
    let cutoff = i64::try_from(cutoff_ms).unwrap_or(i64::MAX);
    let mut query = connection.prepare_cached(
        "SELECT identity, crawl_request FROM visited
         WHERE last_seen_at IS NOT NULL AND last_seen_at <= ?1",
    )?;
    let stale: Vec<(String, String)> = query
        .query_map([cutoff], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if stale.is_empty() {
        return Ok(stale);
    }
    let mut del_visited = connection.prepare_cached("DELETE FROM visited WHERE identity = ?1")?;
    let mut del_learned =
        connection.prepare_cached("DELETE FROM learned_identities WHERE crawl_request = ?1")?;
    let mut del_revisit = connection.prepare_cached("DELETE FROM revisits WHERE work_item = ?1")?;
    let mut del_claim =
        connection.prepare_cached("DELETE FROM open_lastmod_claims WHERE work_item = ?1")?;
    for (identity, crawl_request) in &stale {
        del_visited.execute([identity])?;
        del_learned.execute([crawl_request])?;
        del_revisit.execute([crawl_request])?;
        del_claim.execute([crawl_request])?;
    }
    Ok(stale)
}

/// The Frontier's answer on one hop, as [`redirect_hop`] answers, within
/// the Run's `scope`, which the hop reads nothing of again (#1896), beside
/// `unwritten`, the visits a batching writer has not committed, when the
/// Run holds them. A function of its own, never inlined, so that `xtask
/// counts`' Callgrind run can name the hop's work (ADR 0140).
///
/// # Errors
///
/// As [`redirect_hop`].
#[inline(never)]
pub fn admit_hop(
    connection: &Connection,
    (scope, unwritten): (&Scope, Option<&UnwrittenVisits>),
    policy: &Policy,
    crawl_request: &str,
    hop: (&Url, &HttpMethod, Option<&[u8]>),
) -> rusqlite::Result<Hop> {
    let (url, method, body) = hop;
    let holding = unwritten.map(UnwrittenVisits::lock);
    judge_hop(
        connection,
        (scope, policy),
        crawl_request,
        (url, method, body),
        holding.as_ref(),
    )
}

/// Where a redirect hop of the crawl request `crawl_request` to `url`,
/// sent with `method` and `body`, leads it within `scope` and under the
/// Run's domain policy `policy` (ADRs 0093, 0118 and 0120), judged in that
/// order: `OutOfScope` when it leaves the scope, `DomainPolicy` when the
/// policy refuses its host, `Duplicate` when that identity was admitted for
/// another request, else `Follow`, a hop back to the request's own
/// identity included.
///
/// # Errors
///
/// When the run file cannot be read.
pub fn redirect_hop(
    connection: &Connection,
    scope: &Scope,
    policy: &Policy,
    crawl_request: &str,
    url: &Url,
    method: &HttpMethod,
    body: Option<&[u8]>,
) -> rusqlite::Result<Hop> {
    judge_hop(
        connection,
        (scope, policy),
        crawl_request,
        (url, method, body),
        None,
    )
}

/// Where a redirect hop leads a crawl request, as [`redirect_hop`] judges
/// it, beside `held`, the visits a batching writer has not committed.
fn judge_hop(
    connection: &Connection,
    (scope, policy): (&Scope, &Policy),
    crawl_request: &str,
    (url, method, body): (&Url, &HttpMethod, Option<&[u8]>),
    held: Option<&Holding<'_>>,
) -> rusqlite::Result<Hop> {
    match rewrite(connection, scope, policy, url)? {
        Some(SkipReason::OutOfScope) => return Ok(Hop::OutOfScope),
        Some(_) => return Ok(Hop::DomainPolicy),
        None => {}
    }
    let hop = reached_identities(connection, url, method, body)?;
    let seen = seen(connection, &hop, None, held)?;
    Ok(reached_hop(duplicate(&seen, crawl_request)))
}

/// Why a crawl request sent on to `url`, by a Hook's rewrite or a redirect
/// hop, ends `skipped`, judged as an enqueue is (ADRs 0093, 0104 and 0120):
/// `out_of_scope` when it leaves `scope`, else `domain_policy` when the
/// Run's domain policy `policy` refuses its host, each read as the WHATWG
/// parser leaves it; `None` when it goes on.
///
/// # Errors
///
/// When the run file cannot be read.
pub fn rewrite(
    connection: &Connection,
    scope: &Scope,
    policy: &Policy,
    url: &Url,
) -> rusqlite::Result<Option<SkipReason>> {
    if !scope.admits(connection, url, Narrowing::none())? {
        return Ok(Some(SkipReason::OutOfScope));
    }
    let request = Request {
        url: url.as_str(),
        kind: RequestKind::Fetch,
    };
    Ok(matches!(judge(&request, policy), Judgment::Refused(_)).then_some(SkipReason::DomainPolicy))
}

/// Records the final URL `url` a redirect led the crawl request
/// `crawl_request` to, sent with `method` and `body`, under its key as
/// visited, so a later enqueue of it is a `duplicate` (ADR 0120), and
/// answers whether the request goes on: `Duplicate` when another request
/// was admitted for, or reached, that key meanwhile, between the hop's
/// check ([`redirect_hop`]) and its document's arrival, which leaves the
/// key that request's, else `Follow`. The check and the record are one
/// write, so of two chains reaching one key at once, only the first
/// records it (ADR 0120's #832 note).
///
/// # Errors
///
/// When the run file cannot be written.
pub fn redirect_reached(
    connection: &Connection,
    crawl_request: &str,
    url: &Url,
    method: &HttpMethod,
    body: Option<&[u8]>,
) -> rusqlite::Result<Hop> {
    admit_reached(connection, None, crawl_request, (url, method, body))
}

/// Records a redirect chain's end as [`redirect_reached`] does, beside
/// `unwritten`, the visits a batching writer has not committed, when the
/// Run holds them, which this one joins until its batch commits (#2168).
///
/// # Errors
///
/// When the run file cannot be written.
pub fn admit_reached(
    connection: &Connection,
    unwritten: Option<&UnwrittenVisits>,
    crawl_request: &str,
    (url, method, body): (&Url, &HttpMethod, Option<&[u8]>),
) -> rusqlite::Result<Hop> {
    let mut holding = unwritten.map(UnwrittenVisits::lock);
    let reached = reached_identities(connection, url, method, body)?;
    let seen = seen(connection, &reached, None, holding.as_ref())?;
    if duplicate(&seen, crawl_request) {
        return Ok(Hop::Duplicate);
    }
    visit_all(connection, &reached, crawl_request)?;
    if let Some(holding) = &mut holding {
        holding.written(reached.plain(), reached.learned(), crawl_request);
    }
    Ok(Hop::Follow)
}

/// The hop answer of a chain's end that `duplicate` says.
const fn reached_hop(duplicate: bool) -> Hop {
    if duplicate {
        Hop::Duplicate
    } else {
        Hop::Follow
    }
}

/// The query parameters a key drops by name: `Crawl4AI`'s click IDs.
const TRACKING: [&str; 2] = ["gclid", "fbclid"];

/// The query parameters a key drops by their name's prefix: Crawlee's.
const TRACKING_PREFIX: &str = "utm_";

/// The Servlet session path parameter's name (Jakarta Servlet 6.0 §7.1.3),
/// matched in any case.
const SESSION_PARAMETER: &str = "jsessionid";

/// The key of `url`, as parsed: the URL's part of a crawl request's
/// identity, by ADR 0120's fixed rules, in order. Hexadecimal digits of
/// the path's and the query's percent-encodings are uppercased and
/// percent-encoded unreserved characters decoded (RFC 3986 §6.2.2),
/// unless decoding would make a new percent-encoding with a `%` written
/// as is; the
/// fragment is dropped; a `;jsessionid=` path parameter is dropped, unless
/// that leaves a dot segment; and
/// the query's `utm_*`, `gclid` and `fbclid` parameters and empty pairs
/// are dropped and the rest sorted by name, keeping the order of one
/// name's values, an empty query dropped. Nothing else changes: the
/// path's case, `%2F` against `/` and `+` against `%20` stay apart.
pub fn url_key(url: &Url) -> String {
    let mut key = url[..Position::BeforePath].to_owned();
    let path = normalize_encoding(&url[Position::BeforePath..Position::AfterPath]);
    let mut segments = path.split('/').map(without_session);
    if let Some(first) = segments.next() {
        key.push_str(&first);
    }
    for segment in segments {
        key.push('/');
        key.push_str(&segment);
    }
    if let Some(query) = url.query() {
        let query = normalize_encoding(query);
        let mut pairs: Vec<&str> = query
            .split('&')
            .filter(|pair| !pair.is_empty() && !is_tracking(name(pair)))
            .collect();
        pairs.sort_by_key(|pair| name(pair));
        if !pairs.is_empty() {
            key.push('?');
            key.push_str(&pairs.join("&"));
        }
    }
    key
}

/// The name of a query pair: what precedes its first `=`.
fn name(pair: &str) -> &str {
    pair.split_once('=').map_or(pair, |(name, _)| name)
}

fn is_tracking(name: &str) -> bool {
    name.starts_with(TRACKING_PREFIX) || TRACKING.contains(&name)
}

/// A path segment without its `;jsessionid=` parameters, unless dropping
/// them would leave a dot segment, which the parser would then resolve:
/// such a segment stays as written, so the key of a key is itself and
/// `a/.;jsessionid=1/b` keeps apart from `a/b`.
fn without_session(segment: &str) -> String {
    let mut parameters = segment.split(';');
    let mut kept = parameters.next().unwrap_or_default().to_owned();
    for parameter in parameters {
        let is_session = parameter
            .split_once('=')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case(SESSION_PARAMETER));
        if !is_session {
            kept.push(';');
            kept.push_str(parameter);
        }
    }
    if matches!(kept.as_str(), "." | "..") {
        return segment.to_owned();
    }
    kept
}

/// `text` with each percent-encoded unreserved character decoded and every
/// other percent-encoding's hexadecimal digits uppercased (RFC 3986
/// §6.2.2.1 and §6.2.2.2); a `%` not followed by two hexadecimal digits
/// stays as written. Decoding never makes a percent-encoding the text did
/// not hold: an encoded hexadecimal digit right after such a `%`, or after
/// it and one digit, stays encoded, so `%3%30` keeps apart from `%30` as
/// the WHATWG URL Standard's percent-decoding keeps them, and the key of a
/// key is itself.
fn normalize_encoding(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut normalized = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        let encoded = (bytes[at] == b'%')
            .then(|| Some((hex(*bytes.get(at + 1)?)?, hex(*bytes.get(at + 2)?)?)))
            .flatten();
        if let Some((high, low)) = encoded {
            let byte = high * 16 + low;
            let is_unreserved =
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
            if is_unreserved && !(byte.is_ascii_hexdigit() && ends_in_stray_percent(&normalized)) {
                normalized.push(char::from(byte));
            } else {
                normalized.push('%');
                normalized.push(char::from(bytes[at + 1].to_ascii_uppercase()));
                normalized.push(char::from(bytes[at + 2].to_ascii_uppercase()));
            }
            at += 3;
        } else {
            let next = text[at..]
                .char_indices()
                .nth(1)
                .map_or(text.len(), |(offset, _)| at + offset);
            normalized.push_str(&text[at..next]);
            at = next;
        }
    }
    normalized
}

/// Whether `normalized` ends in a `%` not followed by two hexadecimal
/// digits, alone or with one digit, so a hexadecimal digit written next
/// would start or complete a percent-encoding. Every percent-encoding
/// `normalize_encoding` writes is whole, so such a `%` is one the text
/// held as written.
fn ends_in_stray_percent(normalized: &str) -> bool {
    match normalized.as_bytes() {
        [.., b'%'] => true,
        [.., b'%', digit] => digit.is_ascii_hexdigit(),
        _ => false,
    }
}

/// The fuzz target's body for the URL key (ADR 0067): reads `data` as an
/// `href` on a page, resolved as the Frontier resolves an enqueue; the key
/// of a URL that parses must be a URL whose key is itself. It panics only
/// on a bug.
pub fn fuzz_url_key(data: &[u8]) {
    let href = String::from_utf8_lossy(data);
    let base = Url::parse("http://shop.test/shelf/page;v=1?b=2&a=1#top")
        .expect("invariant: the base URL parses");
    let Ok(url) = crate::url::parse(&href, Some(&base)) else {
        return;
    };
    let key = url_key(&url);
    let reparsed = Url::parse(&key).expect("invariant: a URL's key is a URL");
    assert_eq!(url_key(&reparsed), key, "a key's key is the key itself");
}

/// The value of a hexadecimal digit.
fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

mod chain_end;
mod merging;

pub use chain_end::{PendingVisit, Reached, hold_reached, visit_pending};
use chain_end::{duplicate, reached_identities};
#[cfg(test)]
pub(crate) use merging::SLICE;
pub(crate) use merging::{FIRST_VISITED, keep_learned, merge_learned, unmerge};

#[cfg(test)]
mod tests;
