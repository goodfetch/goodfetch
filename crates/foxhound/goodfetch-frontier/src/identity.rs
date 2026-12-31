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

use goodfetch_engine::egress::{Policy, RequestKind, judge_url};
use goodfetch_engine::run_state::RunStateTables;
use goodfetch_protocol::foxhound::frontier::{HttpMethod, NotAddedReason};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use rusqlite::{Connection, OptionalExtension as _};
use url::Url;

use crate::rules;
use crate::scope::{Narrowing, Scope};
use crate::staged::StagedVisits;
use crate::unwritten::{Holding, LearnedRules, Lookup, UnwrittenVisits};

mod chain_end;
mod key;
pub(crate) mod merging;

pub use chain_end::{PendingVisit, Reached};
pub use key::{Declared, canonical_identity, declared_key_of, fuzz_url_key, url_key};
pub(crate) use key::{Fixed, Identities, Seen, keyed, keyed_ref};
pub(crate) use merging::{FIRST_VISITED, keep_learned, rekey_learned};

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

/// A redirect hop's target URL, HTTP method, and optional request body.
#[derive(Clone, Copy, Debug)]
pub struct HopRequest<'a> {
    /// Target URL of the hop.
    pub url: &'a Url,
    /// HTTP method used for the hop.
    pub method: &'a HttpMethod,
    /// Optional request body bytes sent with the hop.
    pub body: Option<&'a [u8]>,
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

impl Fixed {
    /// Checks whether a learned rule refuses this request's keyed URL.
    pub(crate) fn rule_refusal(
        &self,
        connection: &Connection,
        learning: bool,
        held: Option<&LearnedRules>,
    ) -> rusqlite::Result<Option<(NotAddedReason, i64)>> {
        rules::refuses(connection, &self.url, learning, held)
    }

    /// Returns this request's keyed URL paired with the keyed referring URL
    /// `from`, ready for admission-evidence learning or deferred batch noting.
    pub(crate) fn admitted_urls(&self, from: Option<&Url>) -> (Url, Option<Url>) {
        (self.url.clone(), from.map(keyed))
    }

    /// Returns this request's keyed URL borrowed alongside the keyed referring
    /// URL `from`, borrowing `from` as well when already canonical (#3488).
    pub(crate) fn admitted_url_refs<'a>(
        &'a self,
        from: Option<&'a Url>,
    ) -> (&'a Url, Option<Cow<'a, Url>>) {
        (&self.url, from.map(keyed_ref))
    }

    /// The learned identity of this request, with the rules that changed it,
    /// when the learned rules of the run file `connection` holds, or
    /// memory's, `held`, change it.
    fn learned_of(
        &self,
        connection: &Connection,
        held: Option<&LearnedRules>,
    ) -> rusqlite::Result<Option<(String, Vec<i64>)>> {
        if self.key.is_none() {
            return Ok(None);
        }
        let (merged, rules) = rules::without_learned(connection, &self.url, held)?;
        if rules.is_empty() {
            return Ok(None);
        }
        Ok(self.learned(&merged).map(|learned| (learned, rules)))
    }

    /// Resolves this request's learned identity using `holding`'s in-memory
    /// learned rules when available (counting a state read on fallback), or
    /// returns `None` without touching SQLite when `learning` is false.
    fn resolve_learned(
        &self,
        connection: &Connection,
        learning: bool,
        holding: Option<&Holding<'_>>,
    ) -> rusqlite::Result<Option<(String, Vec<i64>)>> {
        if !learning {
            return Ok(None);
        }
        let held = holding.and_then(Holding::rules);
        if held.is_none()
            && let Some(holding) = holding
        {
            holding.reads_state();
        }
        self.learned_of(connection, held)
    }

    /// The identities of this request under the learned rules of the run file
    /// `connection` holds, or `holding`'s memory, when `learning` is true;
    /// otherwise its fixed identity alone, reading nothing.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn identities<'a>(
        &'a self,
        connection: &Connection,
        learning: bool,
        holding: Option<&Holding<'_>>,
    ) -> rusqlite::Result<Identities<'a>> {
        let learned = self.resolve_learned(connection, learning, holding)?;
        Ok(Identities {
            plain: Cow::Borrowed(&self.plain),
            learned,
            learning,
        })
    }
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
fn visitor(connection: &Connection, identity: &str) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached(VISITOR)?
        .query_row([identity], |row| row.get(0))
        .optional()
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

/// Adds `identities` to the visited set for `crawl_request`, returning its
/// learned identity and rule when the learned rules changed it.
///
/// # Errors
///
/// When the run file cannot be written.
pub(crate) fn visit_all<'a>(
    connection: &Connection,
    identities: &'a Identities<'_>,
    crawl_request: &str,
) -> rusqlite::Result<Option<(&'a str, i64)>> {
    visit(connection, &identities.plain, crawl_request)?;
    let learned = identities.learned();
    if let Some((learned, rule)) = learned {
        learn_identity(connection, learned, rule, crawl_request)?;
    }
    Ok(learned)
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

/// Adds `identity` to the visited set for `crawl_request`, unless it is
/// there already.
fn visit(connection: &Connection, identity: &str, crawl_request: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)
             ON CONFLICT (identity) DO NOTHING",
        )?
        .execute((identity, crawl_request))?;
    Ok(())
}

/// The identities of a redirect chain's end at `url`, sent with `method`
/// and `body`, reading held learned rules from `holding` when present and
/// skipping learned-rule lookups when `learning` is false.
fn reached_identities(
    connection: &Connection,
    url: &Url,
    method: &HttpMethod,
    body: Option<&[u8]>,
    learning: bool,
    holding: Option<&Holding<'_>>,
) -> rusqlite::Result<Identities<'static>> {
    let fixed = Fixed::of(
        url,
        Declared {
            method,
            body,
            key: None,
            keeps_fragment: false,
        },
    );
    let learned = fixed.resolve_learned(connection, learning, holding)?;
    Ok(Identities {
        plain: Cow::Owned(fixed.plain),
        learned,
        learning,
    })
}

/// Whether `seen` makes a hop of `crawl_request` a `duplicate`: another
/// request was admitted for, or reached, its key.
fn duplicate(seen: &Seen, crawl_request: &str) -> bool {
    match seen {
        Seen::Visited(visitor)
        | Seen::Merged {
            crawl_request: visitor,
            ..
        } => visitor != crawl_request,
        Seen::New => false,
    }
}

/// The hop answer of a chain's end that `duplicate` says.
const fn reached_hop(duplicate: bool) -> Hop {
    if duplicate {
        Hop::Duplicate
    } else {
        Hop::Follow
    }
}

/// Read/write access to the Frontier's visited set on a run-file connection,
/// optionally paired with a batching writer's [`UnwrittenVisits`] memory.
#[derive(Clone, Copy)]
pub struct VisitedStore<'a> {
    connection: &'a Connection,
    unwritten: Option<&'a UnwrittenVisits>,
}

const _: () = assert!(std::mem::size_of::<VisitedStore<'_>>() == 2 * std::mem::size_of::<usize>());

impl std::fmt::Debug for VisitedStore<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VisitedStore")
            .field("has_unwritten", &self.unwritten.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> VisitedStore<'a> {
    /// Creates a visited-set store bound to `connection` with no unwritten
    /// memory attached.
    #[must_use]
    pub const fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            unwritten: None,
        }
    }

    /// Pairs this store with the batching writer's `unwritten` memory.
    #[must_use]
    pub const fn with_unwritten(mut self, unwritten: Option<&'a UnwrittenVisits>) -> Self {
        self.unwritten = unwritten;
        self
    }

    /// Reads from the visited set on this reader connection, in one
    /// transaction, each identity `lookup`, a links batch's, reads, and keeps
    /// their answers in `unwritten` for the batch's job (#2169).
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub fn read_lookup(
        &self,
        unwritten: &UnwrittenVisits,
        lookup: &Lookup,
    ) -> rusqlite::Result<()> {
        unwritten.read_lookup(lookup, |identity| visitor(self.connection, identity))
    }

    /// Creates secondary lookup indexes used only when `crawl.continuous.forget_after`
    /// is enabled, keeping batch crawls and non-forgetting Continuous crawls free of
    /// extra index writes (ADR 0139, ADR 0140).
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub fn ensure_forget_indexes(&self) -> rusqlite::Result<()> {
        self.connection.execute_batch(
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
    pub fn touch_visited(&self, crawl_request: &str, seen_at_ms: u64) -> rusqlite::Result<()> {
        let seen_at = i64::try_from(seen_at_ms).unwrap_or(i64::MAX);
        self.connection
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
    pub fn stamp_unseen(&self, seen_at_ms: u64) -> rusqlite::Result<()> {
        let seen_at = i64::try_from(seen_at_ms).unwrap_or(i64::MAX);
        self.connection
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
    pub fn forget_stale(&self, cutoff_ms: u64) -> rusqlite::Result<Vec<(String, String)>> {
        let cutoff = i64::try_from(cutoff_ms).unwrap_or(i64::MAX);
        let mut query = self.connection.prepare_cached(
            "SELECT identity, crawl_request FROM visited
             WHERE last_seen_at IS NOT NULL AND last_seen_at <= ?1",
        )?;
        let stale: Vec<(String, String)> = query
            .query_map([cutoff], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if stale.is_empty() {
            return Ok(stale);
        }
        let mut del_visited = self
            .connection
            .prepare_cached("DELETE FROM visited WHERE identity = ?1")?;
        let mut del_learned = self
            .connection
            .prepare_cached("DELETE FROM learned_identities WHERE crawl_request = ?1")?;
        let mut del_revisit = self
            .connection
            .prepare_cached("DELETE FROM revisits WHERE work_item = ?1")?;
        let mut del_claim = self
            .connection
            .prepare_cached("DELETE FROM open_lastmod_claims WHERE work_item = ?1")?;
        for (identity, crawl_request) in &stale {
            del_visited.execute([identity])?;
            del_learned.execute([crawl_request])?;
            del_revisit.execute([crawl_request])?;
            del_claim.execute([crawl_request])?;
        }
        Ok(stale)
    }

    /// Where a redirect hop of the crawl request `crawl_request` to `hop`'s
    /// URL, sent with its method and body, leads it within `scope` and under
    /// the Run's domain policy `policy` (ADRs 0093, 0118 and 0120), judged in
    /// that order: `OutOfScope` when it leaves the scope, `DomainPolicy` when
    /// the policy refuses its host, `Duplicate` when that identity was
    /// admitted for another request, else `Follow`, a hop back to the
    /// request's own identity included.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    fn redirect_hop(
        &self,
        scope: &Scope,
        policy: &Policy,
        crawl_request: &str,
        hop: HopRequest<'_>,
        learning: bool,
    ) -> rusqlite::Result<Hop> {
        let HopRequest { url, method, body } = hop;
        // Check scope/policy before locking `self.unwritten` because
        // `Scope::reached` locks `self.unwritten` internally.
        match self.rewrite(scope, policy, url)? {
            Some(SkipReason::OutOfScope) => return Ok(Hop::OutOfScope),
            Some(_) => return Ok(Hop::DomainPolicy),
            None => {}
        }
        let holding = self.unwritten.map(UnwrittenVisits::lock);
        let reached = reached_identities(
            self.connection,
            url,
            method,
            body,
            learning,
            holding.as_ref(),
        )?;
        let found = seen(self.connection, &reached, None, holding.as_ref())?;
        Ok(reached_hop(duplicate(&found, crawl_request)))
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
    pub(crate) fn rewrite(
        &self,
        scope: &Scope,
        policy: &Policy,
        url: &Url,
    ) -> rusqlite::Result<Option<SkipReason>> {
        if !scope.lets_through(url, Narrowing::none())
            || !scope.reached(self.connection, url, &scope.asks(url), None, self.unwritten)?
        {
            return Ok(Some(SkipReason::OutOfScope));
        }
        Ok(judge_url(url, RequestKind::Fetch, policy)
            .is_err()
            .then_some(SkipReason::DomainPolicy))
    }

    /// Records the final URL a redirect led the crawl request `crawl_request`
    /// to, sent with `hop`'s method and body, under its key as visited, so a
    /// later enqueue of it is a `duplicate` (ADR 0120), beside any unwritten
    /// visits attached to this store (#2168), and answers whether the request
    /// goes on: `Duplicate` when another request was admitted for, or reached,
    /// that key meanwhile, else `Follow`. The check and the record are one
    /// write, so of two chains reaching one key at once, only the first
    /// records it (ADR 0120's #832 note).
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub fn admit_reached(&self, crawl_request: &str, hop: HopRequest<'_>) -> rusqlite::Result<Hop> {
        let HopRequest { url, method, body } = hop;
        let mut holding = self.unwritten.map(UnwrittenVisits::lock);
        let reached =
            reached_identities(self.connection, url, method, body, true, holding.as_ref())?;
        let found = seen(self.connection, &reached, None, holding.as_ref())?;
        if duplicate(&found, crawl_request) {
            return Ok(Hop::Duplicate);
        }
        let learned = visit_all(self.connection, &reached, crawl_request)?;
        if let Some(holding) = &mut holding {
            holding.written(reached.plain(), learned, crawl_request);
        }
        Ok(Hop::Follow)
    }

    /// Where the redirect chain of the crawl request `crawl_request` ends,
    /// at `hop`, judged on this reader connection beside `unwritten`, the
    /// visits a batching writer has not committed, as [`Self::admit_reached`]
    /// judges it: on `Follow`, its identities are held as pending, so no
    /// admission or other chain takes them before its visit job runs.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub fn hold_reached(
        &self,
        unwritten: &UnwrittenVisits,
        crawl_request: &str,
        hop: HopRequest<'_>,
    ) -> rusqlite::Result<Reached> {
        let HopRequest { url, method, body } = hop;
        let mut holding = unwritten.lock();
        let reached = reached_identities(self.connection, url, method, body, true, Some(&holding))?;
        if duplicate(
            &seen(self.connection, &reached, None, Some(&holding))?,
            crawl_request,
        ) {
            return Ok(Reached::Duplicate);
        }
        let pending = holding.hold(reached.plain(), reached.learned(), crawl_request);
        Ok(Reached::Follow(PendingVisit {
            pending,
            crawl_request: crawl_request.to_owned(),
            identities: reached,
        }))
    }

    /// Visits `pending`, a chain's end held as pending, on this writer
    /// connection, as [`Self::admit_reached`] visits it, beside any unwritten
    /// visits attached to this store.
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub fn visit_pending(&self, pending: PendingVisit) -> rusqlite::Result<()> {
        let PendingVisit {
            pending,
            crawl_request,
            identities,
        } = pending;
        let mut holding = self.unwritten.map(UnwrittenVisits::lock);
        let learned = visit_all(self.connection, &identities, &crawl_request)?;
        if let Some(holding) = &mut holding {
            holding.written(identities.plain(), learned, &crawl_request);
        }
        pending.done();
        Ok(())
    }
}

/// The Frontier's answer on one hop, as [`VisitedStore::redirect_hop`]
/// answers, within the Run's `scope`, which the hop reads nothing of again
/// (#1896), beside `unwritten`, the visits a batching writer has not
/// committed, when the Run holds them. A function of its own, never inlined,
/// so that `xtask counts`' Callgrind run can name the hop's work (ADR 0140).
///
/// # Errors
///
/// As [`VisitedStore::redirect_hop`].
#[inline(never)]
pub(crate) fn admit_hop(
    connection: &Connection,
    scope: &Scope,
    unwritten: Option<&UnwrittenVisits>,
    policy: &Policy,
    crawl_request: &str,
    hop: HopRequest<'_>,
    learning: bool,
) -> rusqlite::Result<Hop> {
    VisitedStore::new(connection)
        .with_unwritten(unwritten)
        .redirect_hop(scope, policy, crawl_request, hop, learning)
}

#[cfg(test)]
mod tests;
