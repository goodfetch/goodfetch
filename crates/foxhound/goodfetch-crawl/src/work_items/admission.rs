//! Request header validation, seed validation, and Frontier-backed admission
//! into `work_items` (ADRs 0003, 0093, 0103 and 0138): checking request
//! headers and seeds, admitting seeds, sitemaps, syndication feeds and
//! links, tracking reserved [`Positions`], and applying [`Decided`]
//! admissions at attempt commit.
//!
//! Size: one concern, validating and admitting work items through the
//! Frontier into `work_items` (including staged [`Positions`] and
//! [`Decided`] replay), whose helpers share `Coming` and `Positions`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::CallError;
use goodfetch_engine::admission::{Keys, Waiting};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::hostile_input;
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::trap_links::{self, Mark};
use goodfetch_frontier::{
    Candidate, Declared, Entering, Keyed, LANE_FIRST_VISIT, LANE_SOURCE, Url, sitemap, syndication,
};
use goodfetch_protocol::foxhound::crawl::{Seed, SitemapSeed, SyndicationSeed};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpBody, HttpMethod, NotAddedReason};
use goodfetch_protocol::foxhound::hook::is_allowed_crawl_secret_header;
use goodfetch_protocol::foxhound::outcomes::NotAddedAtCommit;
use goodfetch_protocol::hook::{
    HEADER_FORBIDDEN, HeaderForbiddenDetails, is_forbidden_request_header,
};
use goodfetch_protocol::page::request::SecretHeader;
use rusqlite::Connection;
use serde_json::Value;

use super::{AttemptKey, Changed, ENDED, Leased, SUCCEEDED, add, leasable_added, still_leased};
use crate::invariants::Invariants;
use crate::partition::{ForwardedItem, PartitionRouter};

/// What a work item the Frontier admits carries beside its URL.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Adding<'a> {
    /// The method it is sent with.
    pub(crate) method: &'a HttpMethod,
    /// Extra request headers sent with the request, if any.
    pub(crate) headers: Option<&'a BTreeMap<String, String>>,
    /// Extra request headers carrying Secret placeholders, if any (ADRs 0092
    /// and 0104).
    pub(crate) secret_headers: Option<&'a BTreeMap<String, SecretHeader>>,
    /// The body it is sent with, if any.
    pub(crate) body: Option<&'a HttpBody>,
    /// Its Label.
    pub(crate) label: &'a str,
    /// Its Payload.
    pub(crate) payload: Option<&'a Arc<Payload>>,
    /// Its priority within its domain.
    pub(crate) priority: i64,
    /// Whether it goes ahead of every request its domain holds pending.
    pub(crate) forefront: bool,
    /// Its depth: 0 for a seed.
    pub(crate) depth: u32,
    /// Optional initial revisit interval hint in milliseconds (e.g. from a
    /// sitemap `<changefreq>`).
    pub(crate) initial_interval_ms: Option<u64>,
}

/// Whether `byte` is an RFC 9110 / RFC 7230 HTTP header name token byte (`tchar`).
pub(crate) fn is_http_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

/// Checks `headers` on a seed or enqueue: refuses invalid HTTP header names,
/// ADR 0033's forbidden headers (`Host`, `Cookie`, `Authorization`, `Proxy-*`,
/// method overrides) with `header_forbidden`, and CR/LF/NUL characters with
/// `header_value_invalid`.
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_request_headers(headers: &BTreeMap<String, String>) -> Result<(), CallError> {
    for (name, value) in headers {
        hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header name `{name}` is not a valid HTTP header token."),
            ));
        }
        if is_forbidden_request_header(name) {
            return Err(CallError::new(
                &HEADER_FORBIDDEN,
                format!(
                    "The header `{name}` is forbidden on a crawl request: remove it and use the engine's session, proxy or method APIs instead."
                ),
                &HeaderForbiddenDetails { name: name.clone() },
            ));
        }
        hostile_input::check_header_value(name, value).map_err(|invalid| invalid.error())?;
    }
    Ok(())
}

/// Checks `secret_headers` on a seed or enqueue (ADRs 0033, 0092 and 0104):
/// refuses invalid HTTP header names, case-insensitive duplicates or overlap
/// with `plain_headers` (`invalid_params`), CR/LF/NUL characters
/// (`header_value_invalid`), and forbidden headers other than `Authorization`
/// carrying a Secret placeholder optionally after an auth scheme
/// (`header_forbidden`).
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_request_secret_headers(
    plain_headers: &BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    let mut seen: Vec<&str> = Vec::with_capacity(secret_headers.len());
    for (name, header) in secret_headers {
        hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header name `{name}` is not a valid HTTP header token."),
            ));
        }
        if seen
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name))
        {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header `{name}` is named twice in `secret_headers`."),
            ));
        }
        if plain_headers
            .keys()
            .any(|plain| plain.eq_ignore_ascii_case(name))
        {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!(
                    "The header `{name}` cannot appear in both `headers` and `secret_headers`."
                ),
            ));
        }
        if !is_allowed_crawl_secret_header(name, header) {
            return Err(CallError::new(
                &HEADER_FORBIDDEN,
                format!(
                    "The header `{name}` is forbidden on a crawl request: only `Authorization` with a Secret placeholder value (optionally after an auth scheme such as `Bearer `) is allowed."
                ),
                &HeaderForbiddenDetails { name: name.clone() },
            ));
        }
        match header {
            SecretHeader::Value {
                prefix: Some(prefix),
                ..
            } => {
                hostile_input::check_header_value(name, prefix)
                    .map_err(|invalid| invalid.error())?;
            }
            SecretHeader::Basic { username, .. } => {
                hostile_input::check_header_value(name, username)
                    .map_err(|invalid| invalid.error())?;
            }
            SecretHeader::Value { prefix: None, .. } => {}
        }
        seen.push(name);
    }
    Ok(())
}

/// A `GET`, the method of a sitemap's fetch and of its entries.
static GET: LazyLock<HttpMethod> = LazyLock::new(HttpMethod::get);

/// How sitemap `<changefreq>` and `<priority>` hints are applied to admitted
/// entries (`revisit.site_hints.changefreq` and `revisit.site_hints.priority`).
#[derive(Clone, Debug, Default)]
pub(crate) struct SitemapHintPolicy {
    pub(crate) labels: Arc<goodfetch_fetch_tier::LabelSettings>,
    pub(crate) run_changefreq: bool,
    pub(crate) run_priority: bool,
}

impl SitemapHintPolicy {
    fn priority_for(&self, label: &str, raw: Option<f32>) -> i64 {
        if !self
            .labels
            .revisit_site_hints_priority(label, self.run_priority)
        {
            return 0;
        }
        let Some(p) = raw else {
            return 0;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "sitemap priority is validated in 0.0..=1.0, so (p - 0.5) * 100.0 fits in -50..=50"
        )]
        let scaled = ((f64::from(p) - 0.5) * 100.0).round() as i64;
        scaled
    }

    fn initial_interval_for(
        &self,
        label: &str,
        changefreq: Option<sitemap::ChangeFreq>,
    ) -> Option<u64> {
        if !self
            .labels
            .revisit_site_hints_changefreq(label, self.run_changefreq)
        {
            return None;
        }
        changefreq.map(sitemap::ChangeFreq::interval_ms)
    }
}

/// What a sitemap's read adds: its fetch, a `GET` at depth 0 of no Label,
/// which runs no handler and writes no outcome, or one of its entries, a
/// `GET` at depth 0 of its rule's Label, with no Payload (ADR 0093).
fn from_sitemap<'a>(adding: sitemap::Adding<'a>, hints: &SitemapHintPolicy) -> Adding<'a> {
    let (label, priority, initial_interval_ms) = match adding {
        sitemap::Adding::Entry {
            label,
            changefreq,
            priority,
        } => (
            label,
            hints.priority_for(label, priority),
            hints.initial_interval_for(label, changefreq),
        ),
        sitemap::Adding::Sitemap => ("", 0, None),
    };
    Adding {
        method: &GET,
        headers: None,
        secret_headers: None,
        body: None,
        label,
        payload: None,
        priority,
        forefront: false,
        depth: 0,
        initial_interval_ms,
    }
}

/// A seed checked as [`check_seed`] does, its Payload serialized once,
/// for its check and for the run file (#1896).
#[derive(Clone, Debug)]
pub(crate) struct CheckedSeed {
    /// The seed, its Payload taken out into `payload`.
    seed: Seed,
    payload: Option<Arc<Payload>>,
}

impl CheckedSeed {
    /// A sitemap seed the engine adds beside the Client's, which carries
    /// no Payload and whose rules the engine wrote.
    pub(crate) const fn sitemap(seed: SitemapSeed) -> Self {
        Self {
            seed: Seed::Sitemap(seed),
            payload: None,
        }
    }

    /// The seed, its Payload taken out.
    pub(crate) const fn seed(&self) -> &Seed {
        &self.seed
    }
}

/// Checks each of `seeds` as [`check_seed`] does, failing at the first
/// that does not hold.
pub(crate) fn check_seeds(
    invariants: &Invariants,
    seeds: impl IntoIterator<Item = Seed>,
    work: &CountedWork,
) -> Result<Vec<CheckedSeed>, CallError> {
    seeds
        .into_iter()
        .map(|seed| check_seed(invariants, seed, work))
        .collect()
}

/// Checks `seed` before it is admitted: a request's Label, one the crawl
/// declares, and its Payload, serialized once, against its Label's schema
/// and the cap the Run's `invariants` hold, and a sitemap seed's rules,
/// each pattern one the engine matches (`pattern_unsupported`), kept
/// compiled for its sitemaps' reads, and each Label one the crawl declares
/// that takes no Payload, since an entry carries none.
///
/// # Errors
///
/// `label_unknown`, `payload_invalid` or `pattern_unsupported`.
pub(crate) fn check_seed(
    invariants: &Invariants,
    mut seed: Seed,
    work: &CountedWork,
) -> Result<CheckedSeed, CallError> {
    let payloads = invariants.payloads();
    match &mut seed {
        Seed::Request(request) => {
            check_request_headers(&request.headers)?;
            check_request_secret_headers(&request.headers, &request.secret_headers)?;
            let payload = request
                .payload
                .take()
                .map(|payload| Arc::new(Payload::of(payload, work)));
            payloads.check(&request.label, payload.as_deref(), work)?;
            Ok(CheckedSeed { seed, payload })
        }
        Seed::Sitemap(sitemap) => {
            invariants
                .frontier()
                .know_sitemap_rules(&sitemap.rules)
                .map_err(CallError::from)?;
            sitemap
                .rules
                .iter()
                .try_for_each(|rule| payloads.check(&rule.label, None, work))?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
        Seed::Syndication(syndication) => {
            invariants
                .frontier()
                .know_sitemap_rules(&syndication.rules)
                .map_err(CallError::from)?;
            syndication
                .rules
                .iter()
                .try_for_each(|rule| payloads.check(&rule.label, None, work))?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
    }
}

/// Reads `document`, what the sitemap fetch `id` holding its lease under
/// `lease_epoch` gave, admitting its entries and nested sitemaps within the
/// Scope of the Run's `invariants` and under its domain policy `policy`,
/// and ends the fetch, with no outcome. Each work item it adds is keyed
/// under `keys` as it is added, as an attempt's commit keys its links, so
/// its fetch's outcome is the one write its read asks for (#2167); answers
/// them keyed, in order, as they wait for their domains' queues, or `None`
/// when its lease no longer held. What it did counts in `changed`.
pub(crate) fn read_sitemap(
    connection: &Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    (id, lease_epoch): (&str, u64),
    document: &sitemap::Document,
    (options, hints): (sitemap::ReadOptions, &SitemapHintPolicy),
    (keys, work, changed): (&Keys, &CountedWork, &mut Changed),
) -> rusqlite::Result<Option<(Vec<Waiting>, sitemap::ReadOutcome)>> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(None);
    }
    let mut positions = Positions::keying(connection, keys.clone())?;
    let outcome = sitemap::read(
        connection,
        invariants,
        policy,
        id,
        document,
        options,
        work,
        |url, adding| add(connection, &mut positions, url, from_sitemap(adding, hints)),
    )?;
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    changed.fetches_ended += 1;
    Ok(Some((changed.adds(&mut positions), outcome)))
}

/// Reads `document`, what the syndication feed fetch `id` holding its lease
/// under `lease_epoch` gave, admitting its entries in one links batch within
/// `invariants` and `policy` (ADR 0139, ADR 0140 F3), and ends the fetch with
/// no outcome.
pub(crate) fn read_syndication(
    connection: &Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    (id, lease_epoch): (&str, u64),
    document: &syndication::FeedDocument,
    options: sitemap::ReadOptions,
    (keys, work, changed): (&Keys, &CountedWork, &mut Changed),
) -> rusqlite::Result<Option<(Vec<Waiting>, syndication::ReadOutcome)>> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(None);
    }
    let mut positions = Positions::keying(connection, keys.clone())?;
    let no_hints = SitemapHintPolicy::default();
    let outcome = syndication::read(
        connection,
        invariants,
        policy,
        id,
        (document, options),
        work,
        |url, label| {
            add(
                connection,
                &mut positions,
                url,
                from_sitemap(
                    sitemap::Adding::Entry {
                        label,
                        changefreq: None,
                        priority: None,
                    },
                    &no_hints,
                ),
            )
        },
    )?;
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    changed.fetches_ended += 1;
    Ok(Some((changed.adds(&mut positions), outcome)))
}

/// Ends a standing syndication feed fetch whose conditional request answered
/// `304 Not Modified`, incrementing its read count with no new entries.
pub(crate) fn read_syndication_unchanged(
    connection: &Connection,
    (id, lease_epoch): (&str, u64),
    changed: &mut Changed,
) -> rusqlite::Result<bool> {
    if !still_leased(connection, AttemptKey::new(id, lease_epoch))? {
        return Ok(false);
    }
    syndication::record_unchanged_read(connection, id)?;
    connection
        .prepare_cached(ENDED)
        .and_then(|mut cached| cached.execute((SUCCEEDED, id)))?;
    changed.fetches_ended += 1;
    Ok(true)
}

/// Admits RSS/Atom feeds discovered via `<link rel="alternate">` on a page in
/// scope (`crawl.syndication.discover`, ADR 0139), returning the newly added
/// source work items ready to enter their domains' `LANE_SOURCE` queues.
pub(crate) fn admit_discovered_feeds(
    connection: &Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    feeds: &[String],
    label: &str,
    (keys, changed): (&Keys, &mut Changed),
) -> rusqlite::Result<Vec<Leased>> {
    if feeds.is_empty() {
        return Ok(Vec::new());
    }
    let mut positions = Positions::keying(connection, keys.clone())?;
    let rules = vec![goodfetch_protocol::foxhound::crawl::SitemapRule {
        pattern: "**".to_owned(),
        label: label.to_owned(),
    }];
    let no_hints = SitemapHintPolicy::default();
    for feed_url in feeds {
        let seed = SyndicationSeed {
            syndication: feed_url.clone(),
            rules: rules.clone(),
        };
        let answer = syndication::admit_discovered(connection, invariants, policy, &seed, |url| {
            add(
                connection,
                &mut positions,
                url,
                from_sitemap(sitemap::Adding::Sitemap, &no_hints),
            )
        })?;
        if matches!(answer, Enqueued::Added { .. }) {
            positions.mark_syndication_seed();
        }
    }
    let waiting = changed.adds(&mut positions);
    let mut leased = leasable_added(connection, &waiting)?;
    for item in &mut leased {
        item.waiting.lane = LANE_SOURCE;
    }
    Ok(leased)
}

/// Admits each seed through the Frontier within the Run's `invariants` and
/// under its domain policy `policy`, as a pending work item at depth 0 when
/// added, carrying the Payload its check serialized, at its position from
/// `positions`, and answers each seed's answer, in order, its key keeping
/// its URL's fragment when its Label does.
pub(crate) fn admit_seeds(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    policy: &Policy,
    seeds: &[CheckedSeed],
) -> rusqlite::Result<Vec<Enqueued>> {
    seeds
        .iter()
        .map(|checked| {
            let seed = match &checked.seed {
                Seed::Request(seed) => seed,
                Seed::Sitemap(seed) => {
                    let answer = admit_sitemap_seed(
                        connection,
                        positions,
                        invariants.frontier(),
                        policy,
                        seed,
                    )?;
                    if matches!(answer, Enqueued::Added { .. }) {
                        positions.decide(|| {
                            Decided::Sitemap(Box::new((
                                invariants.shared_frontier(),
                                policy.clone(),
                                seed.clone(),
                            )))
                        });
                    }
                    return Ok(answer);
                }
                Seed::Syndication(seed) => {
                    let answer = admit_syndication_seed(
                        connection,
                        positions,
                        invariants.frontier(),
                        policy,
                        seed,
                    )?;
                    if matches!(answer, Enqueued::Added { .. }) {
                        positions.decide(|| {
                            Decided::Syndication(Box::new((
                                invariants.shared_frontier(),
                                policy.clone(),
                                seed.clone(),
                            )))
                        });
                    }
                    return Ok(answer);
                }
            };
            let declared = Declared {
                method: &seed.method,
                body: seed.body.as_ref().map(HttpBody::bytes),
                key: seed.key.as_deref(),
                keeps_fragment: invariants.keeps_fragment(&seed.label),
            };
            let candidate = Candidate::Seed {
                url: &seed.url,
                declared,
            };
            let adding = Adding {
                method: &seed.method,
                headers: (!seed.headers.is_empty()).then_some(&seed.headers),
                secret_headers: (!seed.secret_headers.is_empty()).then_some(&seed.secret_headers),
                body: seed.body.as_ref(),
                label: &seed.label,
                payload: checked.payload.as_ref(),
                priority: seed.priority,
                forefront: seed.forefront,
                depth: 0,
                initial_interval_ms: None,
            };
            admit(connection, positions, invariants, policy, candidate, adding)
        })
        .collect()
}

/// Admits the sitemap seed `seed` through the Frontier within the Run's
/// `invariants` and under its domain policy `policy`: its sitemap's fetch,
/// added at its position from `positions`.
pub(super) fn admit_sitemap_seed(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    seed: &SitemapSeed,
) -> rusqlite::Result<Enqueued> {
    let mut admitting = std::mem::take(&mut positions.admitting);
    let answer = sitemap::admit_seed_in(
        connection,
        invariants,
        policy,
        seed,
        &mut admitting,
        |url| {
            add(
                connection,
                positions,
                url,
                from_sitemap(sitemap::Adding::Sitemap, &SitemapHintPolicy::default()),
            )
        },
    );
    positions.admitting = admitting;
    if matches!(answer, Ok(Enqueued::Added { .. })) {
        positions.sitemap_seed = true;
    }
    answer
}

/// Admits the syndication seed `seed` through the Frontier within `invariants`
/// and `policy`: its feed's fetch, added at its position from `positions`.
fn admit_syndication_seed(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &goodfetch_frontier::Invariants,
    policy: &Policy,
    seed: &SyndicationSeed,
) -> rusqlite::Result<Enqueued> {
    let mut admitting = std::mem::take(&mut positions.admitting);
    let answer = syndication::admit_seed_in(
        connection,
        invariants,
        policy,
        seed,
        &mut admitting,
        |url| {
            add(
                connection,
                positions,
                url,
                from_sitemap(sitemap::Adding::Sitemap, &SitemapHintPolicy::default()),
            )
        },
    );
    positions.admitting = admitting;
    if matches!(answer, Ok(Enqueued::Added { .. })) {
        positions.mark_syndication_seed();
    }
    answer
}

/// Admits `candidate` through the Frontier within the Run's `invariants`
/// and under its domain policy `policy`, as a pending work item carrying
/// `adding` when added, at its position from `positions`, against what
/// `positions` holds beside the run file: an attempt's earlier staged
/// admissions while it stages, what its commit does not add at the commit
/// (ADR 0093). While an attempt stages, a candidate whose judgement wrote
/// to the run file is kept in `positions` as decided, for the attempt's
/// commit to apply (#2245).
pub(crate) fn admit(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    policy: &Policy,
    candidate: Candidate<'_>,
    adding: Adding<'_>,
) -> rusqlite::Result<Enqueued> {
    let (given, keyed, entering) =
        goodfetch_frontier::key_candidate(invariants.frontier(), policy, candidate);
    let coming = Coming {
        given,
        keyed: &keyed,
        entering,
        adding,
        via: Via::Request,
    };
    let (enqueued, again) = coming.admit(
        connection,
        positions,
        invariants.frontier(),
        invariants.partition_router(),
    )?;
    if again {
        positions.decide(|| Decided::Request(Box::new(coming.kept(invariants))));
    }
    Ok(enqueued)
}

/// Whether a link admitted through [`admit_keyed`] was judged by
/// `trap_links` (`crawl.trap_links.avoid` on) or left unjudged (off, so
/// nothing of `trap_links` is read or written).
#[derive(Clone, Copy, Debug)]
pub(crate) enum TrapJudgement {
    /// `crawl.trap_links.avoid` is off: neither mark nor clear trap-link
    /// state.
    Unjudged,
    /// `crawl.trap_links.avoid` is on: the link's suspected trap mark, if
    /// any (`None` for a link a person sees).
    Judged(Option<Mark>),
}

/// Admits the link given as `given` and keyed as `keyed` through the
/// Frontier as [`admit`] does, entering as `entering` says: the part of a
/// page's link's admission that needs the Run's state (#2244), its key
/// made on the task that serves its call. When `trap_judgement` is
/// [`TrapJudgement::Judged`], the request it adds is marked as `suspected`
/// says its link is suspected a trap, and a request it reaches again,
/// answered `duplicate`, is told how it was seen (ADR 0035). While an
/// attempt stages, both are kept in `positions` as decided, for the
/// attempt's commit to apply (#2245).
///
/// # Errors
///
/// The run state's.
pub(crate) fn admit_keyed(
    connection: &Connection,
    positions: &mut Positions,
    invariants: &Invariants,
    (given, keyed): (&str, &Keyed),
    entering: Entering<'_>,
    (adding, trap_judgement): (Adding<'_>, TrapJudgement),
) -> rusqlite::Result<Enqueued> {
    let via = match trap_judgement {
        TrapJudgement::Unjudged => Via::Request,
        TrapJudgement::Judged(suspected) => Via::Link(suspected),
    };
    let coming = Coming {
        given,
        keyed,
        entering,
        adding,
        via,
    };
    let (enqueued, again) = coming.admit(
        connection,
        positions,
        invariants.frontier(),
        invariants.partition_router(),
    )?;
    if again {
        positions.decide(|| Decided::Request(Box::new(coming.kept(invariants))));
    } else if let TrapJudgement::Judged(suspected) = trap_judgement
        && let Enqueued::NotAdded {
            reason: NotAddedReason::Duplicate,
            ..
        } = &enqueued
        && let Some(revealable) = reaching_again(suspected)
    {
        let frontier = invariants.shared_frontier();
        positions.decide(|| Decided::SeenAgain(Box::new((frontier, keyed.clone(), revealable))));
    }
    Ok(enqueued)
}

/// How a link suspected a trap as `suspected` says, or one a person sees
/// (`None`), answered `duplicate`, reaches the request it names again: as
/// one a person sees (`Some(false)`), which clears its mark, as one a
/// person reveals (`Some(true)`), which leaves it followed on every tier,
/// or as a suspected trap (`None`), which leaves its mark as it is.
const fn reaching_again(suspected: Option<Mark>) -> Option<bool> {
    match suspected {
        None => Some(false),
        Some(Mark::Revealable) => Some(true),
        Some(Mark::Hidden) => None,
    }
}

/// What gives a keyed candidate to the crawl.
#[derive(Clone, Copy, Debug)]
enum Via {
    /// A call that names the request itself: a seed, a handler's enqueue.
    Request,
    /// A link of a page, suspected a trap as its mark says (ADR 0035);
    /// `None` for one a person sees.
    Link(Option<Mark>),
}

/// A keyed candidate coming to the part of its admission that needs the
/// Run's state: as it was given and keyed, what it enters the crawl with,
/// what its work item carries and what gives it.
#[derive(Clone, Copy)]
struct Coming<'a> {
    given: &'a str,
    keyed: &'a Keyed,
    entering: Entering<'a>,
    adding: Adding<'a>,
    via: Via,
}

impl Coming<'_> {
    /// Admits it through the Frontier within the Run's `invariants`, at
    /// its position from `positions`, and, for a page's link, marks the
    /// request it adds as its link is suspected, or tells the request it
    /// reaches again how it was seen (ADR 0035). Answers, beside its
    /// answer, whether its judgement wrote to the run file what an
    /// attempt's staging rolls back, so that the attempt's commit judges
    /// it again: it was added, a bound refused it, counted, or a learned
    /// rule merged or refused it, recorded.
    fn admit(
        self,
        connection: &Connection,
        positions: &mut Positions,
        invariants: &goodfetch_frontier::Invariants,
        partition_router: Option<&Arc<dyn PartitionRouter>>,
    ) -> rusqlite::Result<(Enqueued, bool)> {
        // Partitioned crawl F3 routing (ADR 0054, ADR 0140): check domain
        // ownership from the partition map built once per map epoch before
        // touching the local Frontier. Zero extra work when `None`.
        if let Some(router) = partition_router
            && let Some(resolved_url) = self.keyed.url_str()
            && let Some((domain_key, target_partition)) = router.route_url(resolved_url)
        {
            if positions.decided.is_none() {
                let payload_json = self
                    .adding
                    .payload
                    .and_then(|p| serde_json::from_str::<Value>(p.json()).ok());
                positions.forwarded.push(ForwardedItem {
                    url: resolved_url.to_owned(),
                    label: self.adding.label.to_owned(),
                    payload: payload_json,
                    method: self.adding.method.clone(),
                    body: self.adding.body.cloned(),
                    key: None,
                    priority: self.adding.priority,
                    forefront: self.adding.forefront,
                    domain_key,
                    target_partition,
                    map_epoch: router.map_epoch(),
                });
            }
            return Ok((
                Enqueued::Added {
                    id: format!("fwd:{target_partition}"),
                    url: resolved_url.to_owned(),
                },
                positions.decided.is_some(),
            ));
        }
        let left = positions.admitting.left();
        let mut admitting = std::mem::take(&mut positions.admitting);
        let answer = goodfetch_frontier::admit_keyed(
            connection,
            invariants,
            (self.given, self.keyed),
            self.entering,
            &mut admitting,
            |url| super::add(connection, positions, url, self.adding),
        );
        positions.admitting = admitting;
        let enqueued = answer?;
        let again =
            matches!(enqueued, Enqueued::Added { .. }) || positions.admitting.left() != left;
        let Via::Link(suspected) = self.via else {
            return Ok((enqueued, again));
        };
        match &enqueued {
            Enqueued::Added { id, .. } => {
                if let Some(mark) = suspected {
                    trap_links::suspect(connection, invariants.unwritten(), id, mark)?;
                }
            }
            Enqueued::NotAdded {
                reason: NotAddedReason::Duplicate,
                ..
            } => {
                if let Some(revealable) = reaching_again(suspected) {
                    let unwritten = invariants.unwritten();
                    trap_links::seen_again(connection, unwritten, self.keyed, revealable)?;
                }
            }
            Enqueued::NotAdded { .. } => {}
        }
        Ok((enqueued, again))
    }

    /// It, owned, as an attempt's staging keeps a candidate its commit
    /// judges again, within the Run's `invariants`.
    fn kept(self, invariants: &Invariants) -> Request {
        Request {
            invariants: invariants.shared_frontier(),
            partition_router: invariants.partition_router().cloned(),
            given: self.given.to_owned(),
            keyed: self.keyed.clone(),
            from: self.entering.from.cloned(),
            entering: self.entering.depth,
            method: self.adding.method.clone(),
            headers: self.adding.headers.cloned().unwrap_or_default(),
            secret_headers: self.adding.secret_headers.cloned().unwrap_or_default(),
            body: self.adding.body.cloned(),
            label: self.adding.label.to_owned(),
            payload: self.adding.payload.cloned(),
            priority: self.adding.priority,
            forefront: self.adding.forefront,
            depth: self.adding.depth,
            via: self.via,
        }
    }
}

/// What an attempt's staging decided, in the order it decided it, which
/// the attempt's commit applies in place of running the staged admission
/// again (#2245, closing #2069; ADR 0093): each candidate whose judgement
/// wrote to the run file, which the staging rolled back, and each request
/// a link of its page reached again. Any other candidate it answered not
/// added, a plain duplicate or one out of the scope among them, wrote
/// nothing, is decided for good, and is not judged again.
#[derive(Debug)]
pub(crate) enum Decided {
    /// A candidate whose judgement wrote to the run file: a request it
    /// answered `added`, one a bound refused, which the bound counts, or
    /// one a learned rule merged or refused, which the rule records.
    Request(Box<Request>),
    /// A sitemap seed it answered `added`, with the Frontier's invariants
    /// and the domain policy it was admitted under.
    Sitemap(Box<(Arc<goodfetch_frontier::Invariants>, Policy, SitemapSeed)>),
    /// A syndication seed it answered `added`, with the Frontier's invariants
    /// and the domain policy it was admitted under.
    Syndication(Box<(Arc<goodfetch_frontier::Invariants>, Policy, SyndicationSeed)>),
    /// A request the visited set holds that a link of the attempt's page
    /// reached again, seen as `revealable` says (ADR 0035).
    SeenAgain(Box<(Arc<goodfetch_frontier::Invariants>, Keyed, bool)>),
}

/// A candidate an attempt's commit judges again, with all it adds it
/// with: a [`Coming`], owned.
#[derive(Debug)]
pub(crate) struct Request {
    invariants: Arc<goodfetch_frontier::Invariants>,
    partition_router: Option<Arc<dyn PartitionRouter>>,
    given: String,
    keyed: Keyed,
    from: Option<Url>,
    /// The depth it enters the crawl at.
    entering: u32,
    method: HttpMethod,
    headers: BTreeMap<String, String>,
    secret_headers: BTreeMap<String, SecretHeader>,
    body: Option<HttpBody>,
    label: String,
    payload: Option<Arc<Payload>>,
    priority: i64,
    forefront: bool,
    /// Its work item's depth.
    depth: u32,
    via: Via,
}

impl Decided {
    /// The [`PartitionRouter`] carried by this decided admission, if any.
    pub(crate) fn partition_router(&self) -> Option<&Arc<dyn PartitionRouter>> {
        match self {
            Self::Request(request) => request.partition_router.as_ref(),
            Self::Sitemap(_) | Self::Syndication(_) | Self::SeenAgain(_) => None,
        }
    }

    /// Applies it in `connection`'s transaction, at its attempt's commit,
    /// at the position `positions` kept for it. A candidate is judged
    /// again by the part of its admission that needs the Run's state,
    /// which reads the run file as it stands now: a seed that reaches it,
    /// its identity in the visited set, a learned refusal and the Bounds'
    /// counts. It is added, or its refusal counted or recorded, as the
    /// run file now says; a request the staging answered `added` that is
    /// not added is noted in `positions`.
    ///
    /// # Errors
    ///
    /// The run state's.
    pub(crate) fn apply(
        &self,
        connection: &Connection,
        positions: &mut Positions,
    ) -> rusqlite::Result<()> {
        match self {
            Self::Request(request) => {
                let coming = Coming {
                    given: &request.given,
                    keyed: &request.keyed,
                    entering: Entering {
                        from: request.from.as_ref(),
                        depth: request.entering,
                    },
                    adding: Adding {
                        method: &request.method,
                        headers: (!request.headers.is_empty()).then_some(&request.headers),
                        secret_headers: (!request.secret_headers.is_empty())
                            .then_some(&request.secret_headers),
                        body: request.body.as_ref(),
                        label: &request.label,
                        payload: request.payload.as_ref(),
                        priority: request.priority,
                        forefront: request.forefront,
                        depth: request.depth,
                        initial_interval_ms: None,
                    },
                    via: request.via,
                };
                coming
                    .admit(
                        connection,
                        positions,
                        &request.invariants,
                        request.partition_router.as_ref(),
                    )
                    .map(drop)
            }
            Self::Sitemap(seed) => {
                let (invariants, policy, seed) = &**seed;
                admit_sitemap_seed(connection, positions, invariants, policy, seed).map(drop)
            }
            Self::Syndication(seed) => {
                let (invariants, policy, seed) = &**seed;
                admit_syndication_seed(connection, positions, invariants, policy, seed).map(drop)
            }
            Self::SeenAgain(seen) => {
                let (invariants, keyed, revealable) = &**seen;
                trap_links::seen_again(connection, invariants.unwritten(), keyed, *revealable)
            }
        }
    }
}

/// The positions work items are added at, each its ID: after every work
/// item the run file holds and every position reserved for one an attempt
/// staged (ADR 0093), so a staged request keeps the ID its enqueue
/// answered once its attempt commits, and a discarded one leaves a gap.
/// Beside them, what the Frontier admits against beside the run file: an
/// attempt's earlier staged admissions while it stages one more, and the
/// URLs its commit does not add.
#[derive(Debug)]
pub(crate) struct Positions {
    /// The positions the staging of the admission being applied gave each
    /// URL it added.
    kept: BTreeMap<String, u64>,
    /// The URLs of `kept` given their position again.
    used: BTreeSet<String>,
    next: u64,
    /// The positions given during this staging, by URL.
    taken: BTreeMap<String, u64>,
    admitting: goodfetch_frontier::Admitting,
    /// How each work item it adds is keyed as it is added, and those it
    /// keyed, in order: an attempt's commit keys its links so (ADR 0138);
    /// `None` leaves them for the delivery to key.
    keyed: Option<(Keys, Vec<Waiting>)>,
    /// What the admission staged now decided, in order, while an attempt
    /// stages: what its commit applies (#2245).
    decided: Option<Vec<Decided>>,
    /// How many work items it added.
    added: u64,
    /// Whether a sitemap seed is among them.
    sitemap_seed: bool,
    /// Remote-Partition items discovered during this admission batch (always
    /// empty for single-run crawls).
    forwarded: Vec<ForwardedItem>,
    /// Whether a syndication seed is among them.
    syndication_seed: bool,
}

impl Positions {
    /// Hands any remote-Partition items collected during this admission batch
    /// to `router` in one call (ADR 0140, F3).
    pub(crate) fn flush_forwarded(&mut self, router: Option<&Arc<dyn PartitionRouter>>) {
        if !self.forwarded.is_empty()
            && let Some(router) = router
        {
            router.forward(std::mem::take(&mut self.forwarded));
        }
    }

    fn mark_syndication_seed(&mut self) {
        self.syndication_seed = true;
    }

    pub(super) fn apply_adds(&mut self, changed: &mut Changed) -> Vec<Waiting> {
        changed.added += std::mem::take(&mut self.added);
        changed.sitemap_seed |= std::mem::take(&mut self.sitemap_seed);
        changed.syndication_seed |= std::mem::take(&mut self.syndication_seed);
        self.keyed()
    }

    /// The positions after everything the run file `connection` holds,
    /// admitting against the run file alone.
    pub(crate) fn of(connection: &Connection) -> rusqlite::Result<Self> {
        let next: i64 = connection
            .prepare_cached(
                "SELECT max(
                 (SELECT coalesce(max(position), 0) FROM work_items),
                 (SELECT coalesce(max(reserved), 0) FROM work_item_positions)
             ) + 1",
            )
            .and_then(|mut cached| cached.query_row([], |row| row.get(0)))?;
        Ok(Self {
            kept: BTreeMap::new(),
            used: BTreeSet::new(),
            next: u64::try_from(next).unwrap_or(1),
            taken: BTreeMap::new(),
            admitting: goodfetch_frontier::Admitting::RunFile,
            keyed: None,
            decided: None,
            added: 0,
            sitemap_seed: false,
            forwarded: Vec::new(),
            syndication_seed: false,
        })
    }

    /// The same, keying each work item it adds under `keys` as it adds
    /// it: an admission with no attempt, which nothing keys later.
    pub(crate) fn keying(connection: &Connection, keys: Keys) -> rusqlite::Result<Self> {
        Ok(Self {
            keyed: Some((keys, Vec::new())),
            ..Self::of(connection)?
        })
    }

    /// The same, admitting while an attempt stages, against what its
    /// earlier staged admissions did, `earlier`.
    pub(crate) fn staging(
        connection: &Connection,
        earlier: std::sync::Arc<goodfetch_frontier::Staged>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            admitting: goodfetch_frontier::Admitting::Staging {
                earlier,
                now: goodfetch_frontier::Staged::default(),
            },
            decided: Some(Vec::new()),
            ..Self::of(connection)?
        })
    }

    /// Keeps what `decided` answers, while an attempt stages.
    fn decide(&mut self, decided: impl FnOnce() -> Decided) {
        if let Some(kept) = &mut self.decided {
            kept.push(decided());
        }
    }

    /// Reserves in the run file every position given during staging and
    /// consumes this `Positions`, returning what the staged admission decided,
    /// the positions it reserved by URL, and the Frontier changes it staged
    /// beside the run file.
    pub(crate) fn finish_staging(
        mut self,
        connection: &Connection,
    ) -> rusqlite::Result<(
        Vec<Decided>,
        BTreeMap<String, u64>,
        goodfetch_frontier::Staged,
    )> {
        self.reserve(connection)?;
        let decided = self.decided.take().unwrap_or_default();
        let positions = std::mem::take(&mut self.taken);
        // Its `earlier` goes with it, so the entry's own is the one left.
        let staged = match self.admitting {
            goodfetch_frontier::Admitting::Staging { now, .. } => now,
            goodfetch_frontier::Admitting::RunFile
            | goodfetch_frontier::Admitting::Commit { .. } => goodfetch_frontier::Staged::default(),
        };
        Ok((decided, positions, staged))
    }

    /// The same, admitting at an attempt's commit, which notes each URL it
    /// does not add, and keys each work item it adds under `keys`, when
    /// given, as it adds it.
    pub(crate) fn committing(
        connection: &Connection,
        keys: Option<Keys>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            admitting: goodfetch_frontier::Admitting::Commit {
                refused: Vec::new(),
            },
            keyed: keys.map(|keys| (keys, Vec::new())),
            ..Self::of(connection)?
        })
    }

    /// Each work item it added keyed, in order, as it waits for its
    /// domain's queue.
    pub(crate) fn keyed(&mut self) -> Vec<Waiting> {
        self.keyed
            .as_mut()
            .map(|(_, keyed)| std::mem::take(keyed))
            .unwrap_or_default()
    }

    /// Gives each URL in `kept` the position it holds there from now on,
    /// as what an admission staged before decided is applied.
    pub(crate) fn keeping(&mut self, kept: BTreeMap<String, u64>) {
        self.kept = kept;
        self.used.clear();
        self.taken.clear();
        if let goodfetch_frontier::Admitting::Commit { refused } = &mut self.admitting {
            refused.clear();
        }
    }

    /// The domain key for `url`, when these positions key each added item.
    pub(super) fn key_for(&self, url: &str) -> Option<String> {
        self.keyed.as_ref().map(|(keys, _)| keys.key(url))
    }

    /// Notes one work item added at `position` with `id` and optional domain
    /// `key`, queueing it as [`Waiting`] when these positions key added items.
    pub(super) fn record_added(
        &mut self,
        id: &str,
        key: Option<String>,
        adding: Adding<'_>,
        position: i64,
    ) {
        self.added += 1;
        if let (Some(key), Some((_, keyed))) = (key, self.keyed.as_mut()) {
            keyed.push(Waiting {
                id: id.to_owned(),
                key,
                priority: adding.priority,
                order: position,
                forefront: adding.forefront,
                lane: if adding.label.is_empty() {
                    LANE_SOURCE
                } else {
                    LANE_FIRST_VISIT
                },
            });
        }
    }

    /// The position of the work item added at `url`.
    pub(super) fn take(&mut self, url: &str) -> u64 {
        if let Some(kept) = self.kept.get(url) {
            self.used.insert(url.to_owned());
            return *kept;
        }
        let position = self.next;
        self.next += 1;
        self.taken.insert(url.to_owned(), position);
        position
    }

    /// Each request the admission applied at the commit kept a position
    /// for and did not add, since [`Positions::keeping`]: the ID its
    /// staging answered, its URL and why the commit did not add it.
    pub(crate) fn not_added(&self) -> Vec<NotAddedAtCommit> {
        let goodfetch_frontier::Admitting::Commit { refused } = &self.admitting else {
            return Vec::new();
        };
        refused
            .iter()
            .filter(|refused| !self.used.contains(&refused.url))
            .filter_map(|refused| {
                let id = self.kept.get(&refused.url)?;
                Some(NotAddedAtCommit {
                    id: id.to_string(),
                    url: refused.url.clone(),
                    reason: refused.reason.clone(),
                    duplicate_of: refused.duplicate_of.clone(),
                })
            })
            .collect()
    }

    /// Reserves in the run file every position given so far, so that no
    /// later work item takes one, though none of it is written yet.
    fn reserve(&self, connection: &Connection) -> rusqlite::Result<()> {
        connection
            .prepare_cached(
                "INSERT INTO work_item_positions (id, reserved) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET reserved = max(reserved, excluded.reserved)",
            )
            .and_then(|mut cached| cached.execute([super::integer(self.next.saturating_sub(1))]))?;
        Ok(())
    }
}
