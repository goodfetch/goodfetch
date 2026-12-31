//! Fetched-page and redirect-hop evidence learning for no-effect parameters,
//! equivalent forms, contradicting pairs, and trap paths, plus path-pattern
//! generalization (ADRs 0005 and 0120; spec #581).

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::foxhound::report::EquivalentForm;
use rusqlite::{CachedStatement, Connection, OptionalExtension as _, Params};
use url::Url;

use super::{
    CANONICAL_PAGES, Change, Merging, Parts, RuleSpec, Standing, Subject, TRAP_PAGES, TRAP_PATH,
    described, learn_rule,
};
use crate::forms;

/// The rows of learning's evidence that `statement` reads with `params`,
/// each as `read` makes it, counted: the one function a decision reads its
/// evidence through (`F2.evidence_reads`, ADR 0140).
fn read_evidence<T>(
    work: &CountedWork,
    mut statement: CachedStatement<'_>,
    params: impl Params,
    read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let rows = statement
        .query_map(params, read)?
        .collect::<rusqlite::Result<Vec<T>>>()?;
    work.count_many(
        Row::EvidenceReads,
        u64::try_from(rows.len()).unwrap_or(u64::MAX),
    );
    Ok(rows)
}

/// The evidence of the rules that merge URLs, in the run file `connection`
/// holds, whose reads `work` counts.
#[derive(Clone, Copy)]
struct Evidence<'a> {
    connection: &'a Connection,
    work: &'a CountedWork,
}

/// A page as [`learn`] reads it: the crawl request it was fetched for,
/// the key of the URL it was fetched at, its page signature and the key of
/// its `rel=canonical`, if it names one.
pub(crate) struct Page<'a> {
    pub(crate) crawl_request: &'a str,
    pub(crate) key: &'a Url,
    pub(crate) signature: &'a [u8; 32],
    pub(crate) canonical: Option<&'a Url>,
}

/// Learns from `page`, once per crawl request: its pairs with the pages
/// fetched before whose URLs differ from its own only by one parameter or
/// one form, its canonical when that differs from its URL only by a form,
/// and its path pattern's run of pages that brought nothing new; answers
/// each merging rule it taught or stopped.
///
/// # Errors
///
/// When the run file cannot be read or written.
pub(crate) fn learn(
    connection: &Connection,
    page: &Page<'_>,
    work: &CountedWork,
) -> rusqlite::Result<Vec<Change>> {
    let Page {
        crawl_request,
        key,
        signature,
        canonical,
    } = *page;
    let parts = Parts::of(key);
    let query = parts.query_without(None);
    let first_time = connection
        .prepare_cached(
            "INSERT INTO rules_pages (crawl_request, host, path, query, url, signature)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
        )?
        .execute((
            crawl_request,
            parts.host,
            parts.path,
            &query,
            key.as_str(),
            &signature[..],
        ))?;
    if first_time == 0 {
        return Ok(Vec::new());
    }
    let new_signature = connection
        .prepare_cached(
            "INSERT INTO rules_signatures (host, signature) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        )?
        .execute((parts.host, &signature[..]))?
        == 1;
    trap(connection, &parts, key, new_signature)?;
    let mut changes = Vec::new();
    let evidence = Evidence { connection, work };
    for parameter in evidence.pairs(crawl_request, &parts, &query, key, signature)? {
        changes.extend(evidence.judge(parts.host, Subject::Parameter(&parameter))?);
    }
    for (form, host) in evidence.form_pairs(crawl_request, key, signature)? {
        changes.extend(evidence.judge(&host, Subject::Form(form))?);
    }
    if let Some(canonical) = canonical {
        changes.extend(evidence.canonical(key, canonical)?);
    }
    Ok(changes)
}

/// Learns the form a redirect from the URL whose key is `from` to the one
/// whose key is `to` shows, when they differ by one form alone: one
/// redirect is evidence enough (RFC 3986 §6.2.4).
///
/// # Errors
///
/// When the run file cannot be read or written.
pub(crate) fn learn_redirect(
    connection: &Connection,
    from: &Url,
    to: &Url,
    work: &CountedWork,
) -> rusqlite::Result<Option<Change>> {
    let Some((form, host)) = forms::differ_by(from, to) else {
        return Ok(None);
    };
    let evidence = format!(
        "{from} redirected to {to}, which differs from it only by {}.",
        described(form)
    );
    Evidence { connection, work }.learn_merging(&host, Subject::Form(form), &evidence)
}

impl Evidence<'_> {
    /// Where the rule about `subject` on `host` stands.
    fn standing(self, host: &str, subject: Subject<'_>) -> rusqlite::Result<Standing> {
        let (kind, parameter, form) = subject.columns();
        let stopped = self
            .connection
            .prepare_cached(
                "SELECT contradiction IS NOT NULL FROM learned_rules
                 WHERE kind = ?1 AND host = ?2 AND path = '' AND parameter = ?3 AND form = ?4",
            )?
            .query_row((kind, host, &parameter, form), |row| row.get::<_, bool>(0))
            .optional()?;
        Ok(match stopped {
            Some(true) => Standing::Settled,
            Some(false) => Standing::Learned,
            None if self.differs(host, &parameter, form)? => Standing::Settled,
            None => Standing::Undecided,
        })
    }

    /// Pairs the page of `crawl_request` at `key` with each page fetched
    /// before at the URL that differs from `key` only by one form, as that
    /// form's [`Standing`] takes its pairs, and answers each form it paired,
    /// with the host of its rule.
    fn form_pairs(
        self,
        crawl_request: &str,
        key: &Url,
        signature: &[u8; 32],
    ) -> rusqlite::Result<Vec<(EquivalentForm, String)>> {
        let connection = self.connection;
        let mut touched = Vec::new();
        for form in forms::FORMS {
            let (Some(other), Some(host)) = (forms::other(form, key), forms::rule_host(form, key))
            else {
                continue;
            };
            let standing = self.standing(&host, Subject::Form(form))?;
            if standing == Standing::Settled {
                continue;
            }
            let signatures = read_evidence(
                self.work,
                connection.prepare_cached(
                    "SELECT signature FROM rules_pages WHERE url = ?1 AND crawl_request != ?2",
                )?,
                (other.as_str(), crawl_request),
                |row| row.get::<_, Vec<u8>>(0),
            )?;
            let mut paired = false;
            for other_signature in &signatures {
                let matching = *other_signature == signature[..];
                if !standing.takes(matching) {
                    continue;
                }
                connection
                    .prepare_cached(
                        "INSERT INTO rules_pairs (host, parameter, form, one, other, matching)
                         VALUES (?1, '', ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
                    )?
                    .execute((
                        &host,
                        forms::name(form),
                        other.as_str(),
                        key.as_str(),
                        matching,
                    ))?;
                paired = true;
            }
            if paired {
                touched.push((form, host));
            }
        }
        Ok(touched)
    }

    /// Counts the page at `key` toward the form its canonical, whose key is
    /// `canonical`, differs from its URL by, when it differs by one form
    /// alone, and learns that form at [`CANONICAL_PAGES`]. A canonical to
    /// another path or another registrable domain, or the page's own URL, is
    /// no evidence.
    fn canonical(self, key: &Url, canonical: &Url) -> rusqlite::Result<Option<Change>> {
        let connection = self.connection;
        let Some((form, host)) = forms::differ_by(key, canonical) else {
            return Ok(None);
        };
        if self.standing(&host, Subject::Form(form))? != Standing::Undecided {
            return Ok(None);
        }
        let name = forms::name(form);
        connection
            .prepare_cached(
                "INSERT INTO rules_canonicals (host, form, url, canonical)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
            )?
            .execute((&host, name, key.as_str(), canonical.as_str()))?;
        let pages = read_evidence(
            self.work,
            connection.prepare_cached(
                "SELECT url, canonical FROM rules_canonicals WHERE host = ?1 AND form = ?2 ORDER BY url",
            )?,
            (&host, name),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        let count = i64::try_from(pages.len()).unwrap_or(i64::MAX);
        if count < CANONICAL_PAGES {
            return Ok(None);
        }
        let mut evidence = format!(
            "{count} pages named as their `rel=canonical` their own URL but for {}:",
            described(form)
        );
        for (index, (url, canonical)) in pages.iter().enumerate() {
            let separator = if index == 0 { " " } else { "; " };
            write!(evidence, "{separator}{url} names {canonical}")
                .expect("invariant: writing to a String succeeds");
        }
        evidence.push('.');
        self.learn_merging(&host, Subject::Form(form), &evidence)
    }

    /// Learns the rule about `subject` on `host` from `evidence`, unless it
    /// is learned already, stopped, or a pair of its pages differs.
    fn learn_merging(
        self,
        host: &str,
        subject: Subject<'_>,
        evidence: &str,
    ) -> rusqlite::Result<Option<Change>> {
        let connection = self.connection;
        let (kind, parameter, form) = subject.columns();
        if self.differs(host, &parameter, form)? {
            return Ok(None);
        }
        Ok(learn_rule(
            connection,
            RuleSpec {
                kind,
                host,
                path: "",
                parameter: &parameter,
                form,
                evidence,
            },
        )?
        .map(|rule| {
            Change::Learned(Merging {
                rule,
                hosts: subject.hosts(host),
            })
        }))
    }

    /// Whether a pair of pages differing only by `parameter` or `form` on
    /// `host` differed.
    fn differs(self, host: &str, parameter: &str, form: &str) -> rusqlite::Result<bool> {
        let differing = read_evidence(
            self.work,
            self.connection.prepare_cached(
                "SELECT 1 FROM rules_pairs
             WHERE host = ?1 AND parameter = ?2 AND form = ?3 AND matching = 0 LIMIT 1",
            )?,
            (host, parameter, form),
            |_| Ok(()),
        )?;
        Ok(!differing.is_empty())
    }

    /// What the pairs of `subject` on `host` now say: a rule that holds and
    /// met a differing pair stops, naming it; one not yet learned is learned
    /// once its matching pairs reach its threshold and none differs.
    fn judge(self, host: &str, subject: Subject<'_>) -> rusqlite::Result<Option<Change>> {
        let connection = self.connection;
        let (kind, parameter, form) = subject.columns();
        let pairs = read_evidence(
            self.work,
            connection.prepare_cached(
                "SELECT one, other, matching FROM rules_pairs
             WHERE host = ?1 AND parameter = ?2 AND form = ?3 ORDER BY rowid",
            )?,
            (host, &parameter, form),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )?;
        let rule = connection
            .prepare_cached(
                "SELECT id, contradiction IS NOT NULL FROM learned_rules
             WHERE kind = ?1 AND host = ?2 AND path = '' AND parameter = ?3 AND form = ?4",
            )?
            .query_row((kind, host, &parameter, form), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?))
            })
            .optional()?;
        let differing = pairs.iter().rev().find(|(_, _, matching)| !matching);
        match (rule, differing) {
            (Some((rule, false)), Some((one, other, _))) => {
                let contradiction = format!(
                    "{one} and {other}, both fetched and neither redirected, served pages of differing signatures."
                );
                connection
                    .prepare_cached("UPDATE learned_rules SET contradiction = ?1 WHERE id = ?2")?
                    .execute((&contradiction, rule))?;
                Ok(Some(Change::Contradicted(Merging {
                    rule,
                    hosts: subject.hosts(host),
                })))
            }
            (Some(_), _) | (None, Some(_)) => Ok(None),
            (None, None) => {
                let count = i64::try_from(pairs.len()).unwrap_or(i64::MAX);
                if count < subject.threshold() {
                    return Ok(None);
                }
                let mut evidence = format!(
                    "{count} pairs of URLs differing only by {} served pages of matching signatures, and no pair pages of differing ones:",
                    subject.difference()
                );
                for (index, (one, other, _)) in pairs.iter().enumerate() {
                    let separator = if index == 0 { " " } else { "; " };
                    write!(evidence, "{separator}{one} and {other}")
                        .expect("invariant: writing to a String succeeds");
                }
                evidence.push('.');
                self.learn_merging(host, subject, &evidence)
            }
        }
    }

    /// Pairs the page of `crawl_request` at `key` with each page fetched
    /// before whose URL differs from it only by one parameter, on either
    /// side, as that parameter's [`Standing`] takes its pairs, and answers
    /// each parameter it paired. A settled parameter is read and written
    /// nothing; a learned one still leaves its residue, which a differing
    /// page is read against.
    fn pairs(
        self,
        crawl_request: &str,
        parts: &Parts<'_>,
        query: &str,
        key: &Url,
        signature: &[u8; 32],
    ) -> rusqlite::Result<BTreeSet<String>> {
        let connection = self.connection;
        let mut standings: HashMap<String, Standing> = HashMap::new();
        let mut found: Vec<(String, String, Vec<u8>)> = Vec::new();
        for parameter in parts.names() {
            let standing = self.standing(parts.host, Subject::Parameter(parameter))?;
            standings.insert(parameter.to_owned(), standing);
            if standing == Standing::Settled {
                continue;
            }
            let residue = parts.query_without(Some(parameter));
            let others = read_evidence(
                self.work,
                connection.prepare_cached(
                    "SELECT url, signature FROM rules_residues
                     WHERE host = ?1 AND path = ?2 AND residue = ?3 AND parameter = ?4
                     UNION ALL
                     SELECT url, signature FROM rules_pages
                     WHERE host = ?1 AND path = ?2 AND query = ?3 AND crawl_request != ?5",
                )?,
                (parts.host, parts.path, &residue, parameter, crawl_request),
                |row| Ok((parameter.to_owned(), row.get(0)?, row.get(1)?)),
            )?;
            connection
                .prepare_cached(
                    "INSERT INTO rules_residues (crawl_request, parameter, host, path, residue, url, signature)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
                )?
                .execute((
                    crawl_request,
                    parameter,
                    parts.host,
                    parts.path,
                    &residue,
                    key.as_str(),
                    &signature[..],
                ))?;
            found.extend(others);
        }
        let with_one_more = read_evidence(
            self.work,
            connection.prepare_cached(
                "SELECT parameter, url, signature FROM rules_residues
                 WHERE host = ?1 AND path = ?2 AND residue = ?3 AND crawl_request != ?4",
            )?,
            (parts.host, parts.path, query, crawl_request),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        found.extend(with_one_more);
        let mut touched = BTreeSet::new();
        for (parameter, other, other_signature) in found {
            let standing = if let Some(standing) = standings.get(&parameter) {
                *standing
            } else {
                let standing = self.standing(parts.host, Subject::Parameter(&parameter))?;
                standings.insert(parameter.clone(), standing);
                standing
            };
            let matching = other_signature == signature[..];
            if !standing.takes(matching) {
                continue;
            }
            connection
                .prepare_cached(
                    "INSERT INTO rules_pairs (host, parameter, form, one, other, matching)
                     VALUES (?1, ?2, '', ?3, ?4, ?5) ON CONFLICT DO NOTHING",
                )?
                .execute((parts.host, &parameter, &other, key.as_str(), matching))?;
            touched.insert(parameter);
        }
        Ok(touched)
    }
}

/// Counts the page at `key` in its path pattern's run of pages that
/// brought nothing new, which a new signature starts again, and closes the
/// pattern as a trap at [`TRAP_PAGES`].
fn trap(
    connection: &Connection,
    parts: &Parts<'_>,
    key: &Url,
    new_signature: bool,
) -> rusqlite::Result<()> {
    let pattern = pattern(parts.path);
    let closed: bool = connection
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM learned_rules WHERE kind = ?1 AND host = ?2 AND path = ?3)",
        )?
        .query_row((TRAP_PATH, parts.host, pattern.as_ref()), |row| row.get(0))?;
    if closed {
        return Ok(());
    }
    let (streak, first): (i64, Option<String>) = connection
        .prepare_cached(
            "INSERT INTO rules_patterns (host, pattern, streak, first)
             VALUES (?1, ?2, CASE WHEN ?3 THEN 0 ELSE 1 END, CASE WHEN ?3 THEN NULL ELSE ?4 END)
             ON CONFLICT (host, pattern) DO UPDATE SET
                 streak = CASE WHEN ?3 THEN 0 ELSE streak + 1 END,
                 first = CASE WHEN ?3 THEN NULL ELSE coalesce(first, ?4) END
             RETURNING streak, first",
        )?
        .query_row(
            (parts.host, pattern.as_ref(), new_signature, key.as_str()),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
    if streak >= TRAP_PAGES {
        let evidence = format!(
            "{TRAP_PAGES} pages under `{pattern}` in a row, from {} to {key}, brought no new page signature and no URL outside it.",
            first.unwrap_or_default()
        );
        learn_rule(
            connection,
            RuleSpec {
                kind: TRAP_PATH,
                host: parts.host,
                path: pattern.as_ref(),
                parameter: "",
                form: "",
                evidence: &evidence,
            },
        )?;
    }
    Ok(())
}

/// The path pattern of `path`: each segment that is a number, a date or a
/// hexadecimal token written `{number}`, `{date}` or `{hex}`. Borrows `path`
/// unchanged when no segment generalizes (#3488).
pub(crate) fn pattern(path: &str) -> Cow<'_, str> {
    let mut owned: Option<String> = None;
    let mut offset = 0;
    for segment in path.split('/') {
        let replacement = if is_number(segment) {
            Some("{number}")
        } else if is_date(segment) {
            Some("{date}")
        } else if is_hexadecimal(segment) {
            Some("{hex}")
        } else {
            None
        };
        if let Some(replacement) = replacement {
            let out = owned.get_or_insert_with(|| {
                let mut out = String::with_capacity(path.len() + replacement.len());
                out.push_str(&path[..offset]);
                out
            });
            out.push_str(replacement);
        } else if let Some(out) = owned.as_mut() {
            out.push_str(segment);
        }
        offset += segment.len();
        if offset < path.len() {
            if let Some(out) = owned.as_mut() {
                out.push('/');
            }
            offset += 1;
        }
    }
    owned.map_or(Cow::Borrowed(path), Cow::Owned)
}

fn is_number(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `segment` is a date of numbers joined by `-`, `_` or `.`: a
/// year of 4 digits then a month and maybe a day, or a day and a month
/// then the year.
fn is_date(segment: &str) -> bool {
    let mut widths = [0usize; 3];
    let mut count = 0;
    for part in segment.split(['-', '_', '.']) {
        if count == widths.len() || !is_number(part) {
            return false;
        }
        widths[count] = part.len();
        count += 1;
    }
    matches!(
        &widths[..count],
        [4, 1 | 2] | [4, 1 | 2, 1 | 2] | [1 | 2, 1 | 2, 4]
    )
}

/// Whether `segment` is a hexadecimal token: 6 or more hexadecimal digits,
/// with a decimal digit and a letter among them, so that neither a word
/// nor a number is one.
fn is_hexadecimal(segment: &str) -> bool {
    segment.len() >= 6
        && segment.bytes().all(|byte| byte.is_ascii_hexdigit())
        && segment.bytes().any(|byte| byte.is_ascii_digit())
        && segment.bytes().any(|byte| byte.is_ascii_alphabetic())
}
