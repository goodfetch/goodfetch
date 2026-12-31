//! A Run's admission invariants (#1896): the Scope, the Bounds with each
//! path budget's glob compiled, and each sitemap seed's rules compiled,
//! built once as the Run starts or resumes and handed to every admission,
//! so none reads them from the run file or compiles them again.
//!
//! The Scope's strategy and patterns, and the Bounds, are fixed for the
//! Run's life (ADR 0102): a resume records its new Bounds before it builds
//! these. What the Scope's seeds widen stays in the run file, where each
//! admission with no narrowing writes it in the same transaction, and a
//! check looks it up there by a URL's measures.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

use crate::sync::{Mutex, MutexGuard};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::egress::{Policy, RequestKind, judge_url};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::WriteWatch;
use goodfetch_engine::sqlite_store::has_table;
use goodfetch_engine::url_pattern::{UnsupportedPattern, UrlPattern};
use goodfetch_protocol::foxhound::crawl::SitemapRule;
use goodfetch_protocol::foxhound::frontier::NotAddedReason;
use rusqlite::Connection;
use url::{Position, Url};

use crate::behind::{Behind, Lesson, Watches};
use crate::bounds::{Bounds, CompiledBudget, CountSource, SoFar, keep_counts};
use crate::identity::{self, Fixed, Hop, HopRequest, Identities, Seen, VisitedStore, keep_learned};
use crate::learn::{self, EndMerged, PageSeen, Redirect};
use crate::rules;
use crate::scope::{Asked, Narrowing, Scope, ScopeSeed, compile_link_pattern};
use crate::staged::{Admitting, Staged};
use crate::unwritten::{self, Holding, SharedBudget, UnwrittenVisits};

/// Pre-measured candidate attributes checked against the Run's Bounds.
#[derive(Clone, Copy)]
pub(crate) struct BoundsCheck<'a> {
    pub(crate) depth: u64,
    pub(crate) budget_at: Option<usize>,
    pub(crate) shape: Option<&'a NotAddedReason>,
}

/// Pure admission verdict shared by live admission (`admit`) and read-only
/// discovery mapping (`map`), produced before committing any SQLite side
/// effects.
pub(crate) enum Verdict<'a, 'b> {
    /// Eligible for admission under the optional matched path budget.
    Eligible {
        budget: Option<&'b CompiledBudget>,
        identities: Identities<'a>,
    },
    /// Rejected because no Scope seed reaches the URL.
    OutOfScope,
    /// Rejected because its plain or learned identity was already seen.
    Duplicate {
        identities: Identities<'a>,
        seen: Seen,
    },
    /// Rejected by a learned rule (e.g. trap path or cursor pagination).
    RuleRefused { reason: NotAddedReason, rule: i64 },
    /// Rejected by a Run bound, path budget, or URL-shape cap.
    BoundsRefused {
        reason: NotAddedReason,
        budget: Option<&'b CompiledBudget>,
    },
}

/// What every admission of a Run measures a candidate against, built once.
pub struct Invariants {
    scope: Scope,
    bounds: Bounds,
    /// Each of `bounds.path_budgets`' patterns, compiled, paired with its
    /// precomputed storage key and cap, in order.
    budgets: Vec<CompiledBudget>,
    /// Each sitemap seed's rules, compiled, by their JSON as the run file
    /// keeps them with the seed's sitemaps.
    sitemap_rules: Mutex<HashMap<String, Arc<Rules>>>,
    /// The Run's owner, notified if a panic interrupts lock-guarded state
    /// (ADR 0148).
    owner: goodfetch_engine::sync::OwnerSlot,
    /// The visits a batching writer has not committed, held once the Run
    /// batches its writes (#2168).
    unwritten: OnceLock<UnwrittenVisits>,
    /// The Run's counted work, which counts the evidence its admissions
    /// read and write (`F2.admission_evidence`), once the Run counts on it.
    work: OnceLock<CountedWork>,
    /// Learning's evidence, noted until a batch's end teaches it, once the
    /// Run learns behind (#2169).
    behind: OnceLock<Arc<Behind>>,
    /// Continuous crawl's cap on merged URLs kept per Learned rule
    /// (`crawl.continuous.merged_kept`, ADR 0139); unset on batch crawls.
    merged_kept: OnceLock<usize>,
    /// Continuous crawl's `crawl.continuous.forget_after` in milliseconds
    /// (ADR 0139); unset when identities are never forgotten.
    forget_after_ms: OnceLock<u64>,
}

impl fmt::Debug for Invariants {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Invariants")
            .field("scope", &self.scope)
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

impl Invariants {
    /// The invariants of `scope` and `bounds`, each path budget's pattern
    /// compiled.
    ///
    /// # Errors
    ///
    /// The first path budget's pattern the matcher cannot read, which the
    /// start raises as `pattern_unsupported`.
    pub fn new(scope: Scope, bounds: Bounds) -> Result<Self, UnsupportedPattern> {
        let budgets = bounds.compile_path_budgets()?;
        let owner = goodfetch_engine::sync::OwnerSlot::new();
        Ok(Self {
            scope,
            bounds,
            budgets,
            sitemap_rules: Mutex::owned(HashMap::new(), owner.state_owner()),
            owner,
            unwritten: OnceLock::new(),
            work: OnceLock::new(),
            behind: OnceLock::new(),
            merged_kept: OnceLock::new(),
            forget_after_ms: OnceLock::new(),
        })
    }

    /// Binds this Run's owner to the invariants' lock-guarded state (ADR 0148).
    pub fn bind_owner(&self, owner: goodfetch_engine::sync::StateOwner) {
        self.owner.bind(owner);
    }

    /// The invariants the run file `connection` holds, as a Run resumes:
    /// its Scope and Bounds, and the rules of every sitemap it keeps.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read, or holds a pattern the matcher
    /// cannot read.
    pub fn read(connection: &Connection) -> rusqlite::Result<Self> {
        let unreadable =
            |error: UnsupportedPattern| rusqlite::Error::ToSqlConversionFailure(Box::new(error));
        let invariants =
            Self::new(Scope::read(connection)?, Bounds::read(connection)?).map_err(unreadable)?;
        for rules in kept_rules(connection)? {
            if let Ok(given) = serde_json::from_str::<Vec<SitemapRule>>(&rules)
                && let Ok(compiled) = Rules::of(&given)
            {
                invariants.known().insert(rules, Arc::new(compiled));
            }
        }
        Ok(invariants)
    }

    /// Records the Scope and Bounds in the run file `connection` holds.
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub fn record(&self, connection: &Connection) -> rusqlite::Result<()> {
        self.scope.record(connection)?;
        self.bounds.record(connection)
    }

    /// Checks a redirect hop against the Run's scope, policy, and visited set.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub fn admit_hop(
        &self,
        connection: &Connection,
        policy: &Policy,
        crawl_request: &str,
        hop: HopRequest<'_>,
    ) -> rusqlite::Result<Hop> {
        identity::admit_hop(
            connection,
            &self.scope,
            self.unwritten(),
            policy,
            crawl_request,
            hop,
            self.bounds.learning,
        )
    }

    /// Checks a route- or Hook-rewritten URL against the Run's scope and
    /// domain policy without checking duplicate visits (ADR 0104).
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub fn admit_rewrite(
        &self,
        connection: &Connection,
        policy: &Policy,
        url: &Url,
    ) -> rusqlite::Result<Option<goodfetch_protocol::foxhound::outcomes::SkipReason>> {
        VisitedStore::new(connection)
            .with_unwritten(self.unwritten())
            .rewrite(&self.scope, policy, url)
    }

    /// The core statements this Run's invariants prepare once on each writer
    /// connection (Scope lookup, learned rules, visited identities, and
    /// unwritten memory queries).
    pub(crate) fn admission_statements(&self) -> Vec<&'static str> {
        self.scope
            .strategy()
            .query()
            .into_iter()
            .chain([
                rules::STREAK_ENDED,
                rules::OFFSET_SEEN,
                rules::PAGED_OFFSETS,
                rules::HOLDING,
                rules::HELD,
                identity::VISITOR,
                identity::LEARNED,
                identity::FIRST_VISITED,
                unwritten::EVERY_LEARNED,
                unwritten::LEARNED_WITHIN,
            ])
            .collect()
    }

    /// Checks `url` against `narrowing` and the Run's Scope patterns, returning
    /// what the Scope asks its seeds when allowed (`Some(asked)`), or `None`
    /// when narrowed out of scope.
    pub(crate) fn ask_scope(&self, url: &Url, narrowing: Narrowing<'_>) -> Option<Asked> {
        self.scope
            .lets_through(url, narrowing)
            .then(|| self.scope.asks(url))
    }

    /// Whether a seed reaches `url` under the Run's Scope.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn reached(
        &self,
        connection: &Connection,
        url: &Url,
        asked: &Asked,
        staged: Option<&Staged>,
    ) -> rusqlite::Result<bool> {
        self.scope
            .reached(connection, url, asked, staged, self.unwritten())
    }

    /// Measures `url` against the Run's path budgets and URL-shape bounds
    /// from the URL alone, on its page's task (#2244): the matching path
    /// budget's index (if any) and why the URL's shape is refused (if it is).
    pub(crate) fn measure_bounds(&self, url: &Url) -> (Option<usize>, Option<NotAddedReason>) {
        let path_and_query = &url[Position::BeforePath..Position::AfterQuery];
        let budget = self
            .budgets
            .iter()
            .position(|budget| budget.pattern.matches(path_and_query));
        let shape = self.bounds.shape_refuses(url);
        (budget, shape)
    }

    /// Brings the learned rules and identities in `holding` up to date when
    /// the Run learns and `admitting` writes, then computes the candidate's
    /// identities under `fixed`.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn key_identities<'a>(
        &self,
        connection: &Connection,
        fixed: &'a Fixed,
        admitting: &Admitting,
        mut holding: Option<&mut Holding<'_>>,
    ) -> rusqlite::Result<Identities<'a>> {
        if let Some(holding) = holding.as_deref_mut()
            && self.bounds.learning
            && admitting.writes()
        {
            let hosts = rules::keep_held(connection, holding)?;
            keep_learned(connection, holding, &hosts)?;
        }
        fixed.identities(connection, self.bounds.learning, holding.as_deref())
    }

    /// Evaluates Scope seeds, visited/learned identities, learned rule
    /// refusals, and Bounds without writing any SQLite rows.
    ///
    /// Populates `holding` with the [`UnwrittenVisits`] lock after the Scope
    /// seed check so callers that commit (`admit`) retain the lock through the
    /// subsequent visit write (#2168). When `admitting` is `None` (read-only
    /// `crawl.map`), live `learned_rules` are read directly from `connection`
    /// so concurrent mutations take effect immediately.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    #[expect(
        clippy::too_many_arguments,
        reason = "shared pure verdict core threading pre-measured inputs, optional staging, and caller-owned unwritten lock"
    )]
    pub(crate) fn evaluate_verdict<'a, 'b>(
        &'b self,
        connection: &Connection,
        url: &Url,
        asked: Option<&Asked>,
        fixed: &'a Fixed,
        check: BoundsCheck<'_>,
        admitting: Option<&mut Admitting>,
        holding: &mut Option<Holding<'b>>,
    ) -> rusqlite::Result<Verdict<'a, 'b>> {
        if let Some(asked) = asked {
            let staged = admitting.as_deref().and_then(Admitting::earlier);
            if !self.reached(connection, url, asked, staged)? {
                return Ok(Verdict::OutOfScope);
            }
        }
        *holding = self.unwritten().map(UnwrittenVisits::lock);
        let identities = match admitting.as_deref() {
            Some(admitting) => {
                self.key_identities(connection, fixed, admitting, holding.as_mut())?
            }
            None => fixed.identities(connection, self.bounds.learning, None)?,
        };
        let staged_visits = admitting.as_deref().and_then(Admitting::staged_visits);
        let found = identity::seen(connection, &identities, staged_visits, holding.as_ref())?;
        if !matches!(found, Seen::New) {
            return Ok(Verdict::Duplicate {
                identities,
                seen: found,
            });
        }
        let held_rules = admitting
            .as_ref()
            .and_then(|_| holding.as_ref().and_then(Holding::rules));
        if let Some((reason, rule)) =
            fixed.rule_refusal(connection, self.bounds.learning, held_rules)?
        {
            return Ok(Verdict::RuleRefused { reason, rule });
        }
        let budget = check.budget_at.and_then(|at| self.budgets.get(at));
        let mut so_far = SoFar {
            connection,
            holding: holding.as_mut(),
            source: match admitting {
                Some(admitting) => CountSource::Admitting(admitting),
                None => CountSource::ReadOnly,
            },
            learning: self.bounds.learning,
        };
        if let Some(reason) = self
            .bounds
            .past(check.depth, budget, &mut so_far)?
            .or_else(|| check.shape.cloned())
        {
            return Ok(Verdict::BoundsRefused { reason, budget });
        }
        Ok(Verdict::Eligible { budget, identities })
    }

    /// Has the Frontier's memory, when the Run holds the batches' visits, read
    /// the learned rules and identities and the Bounds' counts, when one
    /// bounds the requests, from the file on `connection`, the writer's, as
    /// the crawl opens, so no admission's lookup of them reads the file while
    /// memory holds them (#2169). A Run that does not learn reads the rules
    /// too: a link seen again keys its request under them, and none changes.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn keep_memory(&self, connection: &Connection) -> rusqlite::Result<()> {
        let Some(unwritten) = self.unwritten() else {
            return Ok(());
        };
        let mut holding = unwritten.opening();
        let hosts = rules::keep_held(connection, &mut holding)?;
        keep_learned(connection, &mut holding, &hosts)?;
        keep_counts(connection, &self.bounds, &mut holding)
    }

    /// Widens the scope of the run file `connection` holds by the seed
    /// `seed`, noted in `admitting` and in `holding`, the Frontier's memory
    /// under its lock when the Run keeps one, which holds the seed's measure
    /// when `admitting` writes it to the file (#2169).
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub(crate) fn widen(
        &self,
        connection: &Connection,
        seed: &Url,
        admitting: &mut Admitting,
        holding: Option<&mut Holding<'_>>,
    ) -> rusqlite::Result<()> {
        Scope::widen(connection, seed)?;
        admitting.widened(seed);
        if let Some(holding) = holding {
            let measure = admitting
                .writes()
                .then(|| self.scope.seed_key(seed))
                .flatten();
            holding.widened(measure.as_deref());
        }
        Ok(())
    }

    /// Installs transferred [`ScopeSeed`] rows into `scope_seeds` and notes
    /// their measures in [`UnwrittenVisits`] so batched `Scope::reached` checks
    /// immediately observe handed-off seeds (ADR 0054, ADR 0093).
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub fn install_scope_seeds(
        &self,
        connection: &Connection,
        seeds: &[ScopeSeed],
    ) -> rusqlite::Result<()> {
        if seeds.is_empty() {
            return Ok(());
        }
        let mut measures = Vec::new();
        for seed in seeds {
            Scope::insert_seed_row(connection, seed)?;
            if let Some(measure) = self.scope.seed_key_for(seed) {
                measures.push(measure);
            }
        }
        if let Some(unwritten) = self.unwritten() {
            unwritten.note_transferred_seeds(&measures);
        }
        Ok(())
    }

    /// Widens `scope_seeds` for one crawl-wide initial seed URL on a Partition
    /// Run without enqueueing it locally (ADR 0054, ADR 0093): skips URLs that
    /// fail Frontier URL parsing or are refused by `policy`.
    ///
    /// # Errors
    ///
    /// When the run file cannot be written.
    pub fn widen_initial_seed(
        &self,
        connection: &Connection,
        policy: &Policy,
        url: &str,
    ) -> rusqlite::Result<()> {
        let Ok(parsed) = crate::url::parse(url, None) else {
            return Ok(());
        };
        if judge_url(&parsed, RequestKind::Fetch, policy).is_err() {
            return Ok(());
        }
        Scope::widen(connection, &parsed)?;
        if let Some(unwritten) = self.unwritten()
            && let Some(measure) = self.scope.seed_key(&parsed)
        {
            unwritten.note_transferred_seeds(&[measure]);
        }
        Ok(())
    }

    /// Why a nested sitemap at `url` and `level` is refused by the Run's
    /// Bounds, if it is.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub(crate) fn refuses_sitemap(
        &self,
        connection: &Connection,
        (url, level): (&Url, u64),
        budget: Option<&CompiledBudget>,
        admitting: &mut Admitting,
        holding: Option<&mut Holding<'_>>,
    ) -> rusqlite::Result<Option<NotAddedReason>> {
        if self.bounds.refuses_sitemap_nesting(level) {
            return Ok(Some(NotAddedReason::MaxSitemapNesting));
        }
        let mut so_far = SoFar {
            connection,
            holding,
            source: CountSource::Admitting(admitting),
            learning: self.bounds.learning,
        };
        self.bounds.refuses(url, level, budget, &mut so_far)
    }

    /// Holds, from now on, the visits the Run's writer has not committed
    /// (#2168), against `committed`, how many commits it acknowledged, and
    /// keeps those it wrote within `budget`, less what the Run state's
    /// pending work items hold (#2169), measured on `metrics`, keying its
    /// in-memory hash tables from `entropy` (ADR 0059, #4481): a Run whose
    /// writer batches its writes holds them, so a redirect hop is judged on
    /// a reader. Once is enough; a second call changes nothing.
    pub fn hold_unwritten(
        &self,
        budget: SharedBudget,
        committed: impl Fn() -> u64 + Send + Sync + 'static,
        metrics: &Metrics,
        entropy: Entropy,
    ) -> &UnwrittenVisits {
        self.unwritten.get_or_init(|| {
            UnwrittenVisits::owned(
                budget,
                committed,
                metrics,
                self.owner.state_owner(),
                entropy,
            )
        })
    }

    /// Counts, from now on, the evidence the Run's admissions read and
    /// write on `work`, the Run's counted work (`F2.admission_evidence`,
    /// ADR 0140). Once is enough; a second call changes nothing.
    pub fn count_on(&self, work: CountedWork) {
        drop(self.work.set(work));
    }

    /// The Run's counted work, once the Run counts on it
    /// ([`Self::count_on`]).
    pub(crate) fn work(&self) -> Option<&CountedWork> {
        self.work.get()
    }

    /// Learns behind from now on (#2169): neither a page's lesson nor an
    /// admission's evidence is taught on its page's path, but noted, and
    /// taught by [`Self::teach_behind`] at the end of each batch the
    /// Run's writer commits, which tells [`Self::watch`] of its jobs. Once
    /// is enough; a second call changes nothing.
    pub fn learn_behind(&self) {
        let _behind = self.behind.get_or_init(Arc::default);
    }

    /// Notes `lesson`, a fetched page's, for the end of the writer's next
    /// batch to teach, once the Run learns behind ([`Self::learn_behind`]).
    pub fn note(&self, lesson: Lesson) {
        if let Some(behind) = self.behind.get() {
            behind.lesson(lesson);
        } else {
            tracing::warn!(
                "a page's lesson was noted in a Run that does not learn behind, which teaches it nowhere"
            );
        }
    }

    /// Whether evidence noted behind waits for a batch's end to teach it.
    #[must_use]
    pub fn waiting(&self) -> bool {
        self.behind.get().is_some_and(|behind| behind.waiting())
    }

    /// Teaches, in `connection`'s transaction, the writer's, at the end of
    /// a batch, every piece of evidence noted behind, in the order noted,
    /// handing `pending` the requests a rule it teaches merges; `work`
    /// counts the rows of evidence it reads and writes. What it took is
    /// no longer noted, whether it succeeds or not.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read or written: the caller rolls back
    /// what it taught.
    pub fn teach_behind(
        &self,
        connection: &Connection,
        pending: &mut dyn EndMerged,
        work: &CountedWork,
    ) -> rusqlite::Result<()> {
        let merged_kept = self.merged_kept();
        self.behind.get().map_or(Ok(()), |behind| {
            behind.teach(connection, pending, work, merged_kept)
        })
    }

    /// Learns synchronously from `page` while enforcing this Run's
    /// `crawl.continuous.merged_kept` cap when set.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read or written.
    pub fn learn(
        &self,
        connection: &Connection,
        page: PageSeen<'_>,
        pending: &mut dyn EndMerged,
        work: &CountedWork,
    ) -> rusqlite::Result<()> {
        learn::learn_with_cap(connection, page, pending, work, self.merged_kept())
    }

    /// Learns synchronously from `redirect` while enforcing this Run's
    /// `crawl.continuous.merged_kept` cap when set.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read or written.
    pub fn learn_redirect(
        &self,
        connection: &Connection,
        redirect: Redirect<'_>,
        pending: &mut dyn EndMerged,
        work: &CountedWork,
    ) -> rusqlite::Result<()> {
        learn::learn_redirect_with_cap(connection, redirect, pending, work, self.merged_kept())
    }

    /// Sets the per-rule merged URL cap for a Continuous crawl
    /// (`crawl.continuous.merged_kept`, ADR 0139).
    pub fn cap_merged(&self, cap: usize) {
        let _ = self.merged_kept.set(cap);
    }

    /// The per-rule merged URL cap, if set (`None` on batch crawls).
    #[must_use]
    pub(crate) fn merged_kept(&self) -> Option<usize> {
        self.merged_kept.get().copied()
    }

    /// Sets `crawl.continuous.forget_after` in milliseconds (ADR 0139).
    pub fn set_forget_after_ms(&self, ms: u64) {
        let _ = self.forget_after_ms.set(ms);
    }

    /// `crawl.continuous.forget_after` in milliseconds, if set.
    #[must_use]
    pub fn forget_after_ms(&self) -> Option<u64> {
        self.forget_after_ms.get().copied()
    }

    /// The watch the run-state writer tells as each of its jobs begins and
    /// when one fails: of the evidence noted behind, a failed job's taken
    /// back, and of the visits the writer has not committed, once the Run
    /// learns behind ([`Self::learn_behind`]) or holds them
    /// ([`Self::hold_unwritten`]). None before either.
    #[must_use]
    pub fn watch(&self) -> Option<Arc<dyn WriteWatch>> {
        let watches: Vec<Arc<dyn WriteWatch>> = self
            .behind
            .get()
            .map(|behind| Arc::clone(behind) as Arc<dyn WriteWatch>)
            .into_iter()
            .chain(self.unwritten().map(UnwrittenVisits::watch))
            .collect();
        (!watches.is_empty()).then(|| Arc::new(Watches(watches)) as Arc<dyn WriteWatch>)
    }

    /// Learns what the admission of the URL whose key is `key`, a link of
    /// the page whose key is `from`, teaches, on `connection`: noted for a
    /// batch's end when the Run learns behind and the admission `writes`,
    /// nothing when it does not, as its writes are rolled back; taught now
    /// otherwise, counted as a lesson on a page's path
    /// (`F2.page_learning`).
    ///
    /// # Errors
    ///
    /// When the run file cannot be read or written.
    pub(crate) fn admission_evidence(
        &self,
        connection: &Connection,
        (fixed, from): (&identity::Fixed, Option<&Url>),
        writes: bool,
    ) -> rusqlite::Result<()> {
        if !self.bounds.learning {
            return Ok(());
        }
        if let Some(behind) = self.behind.get() {
            if writes {
                let (key, from) = fixed.admitted_urls(from);
                behind.admitted(key, from);
            }
            return Ok(());
        }
        let work = self.work();
        if let Some(work) = work {
            work.count(Row::PageLearning);
        }
        let (key, from) = fixed.admitted_url_refs(from);
        rules::admitted(connection, key, from.as_deref(), work)
    }

    /// The visits the Run's writer has not committed, once the Run holds
    /// them ([`Self::hold_unwritten`]).
    #[must_use]
    pub fn unwritten(&self) -> Option<&UnwrittenVisits> {
        self.unwritten.get()
    }

    /// Has the Frontier's memory, when the Run holds the batches' visits
    /// ([`Self::hold_unwritten`]), read the Scope's seeds and the visits
    /// the run file `connection` holds, a reader's, as the crawl opens,
    /// within the memory budget: a lookup it then answers reads nothing
    /// (#2169).
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub fn fill_memory(&self, connection: &Connection) -> rusqlite::Result<()> {
        self.unwritten().map_or(Ok(()), |unwritten| {
            unwritten.read(connection, self.scope.strategy().seed_keys())
        })
    }

    /// Evicts deleted pending `identities` from the Frontier's in-memory
    /// [`UnwrittenVisits`] after a Partition handoff removes their domain's
    /// pending rows from SQLite (ADR 0054).
    pub fn forget_visited(&self, identities: &[String]) {
        if let Some(unwritten) = self.unwritten() {
            unwritten.forget_visited(identities);
        }
    }

    /// The first path budget whose pattern the path and query of `url`
    /// match: the one that counts it.
    pub(crate) fn budget_of(&self, url: &Url) -> Option<&CompiledBudget> {
        let path_and_query = &url[Position::BeforePath..Position::AfterQuery];
        self.budgets
            .iter()
            .find(|budget| budget.pattern.matches(path_and_query))
    }

    /// Keeps `rules`, a sitemap seed's, compiled unless they are kept, for
    /// every read of its sitemaps.
    ///
    /// # Errors
    ///
    /// The first pattern the matcher cannot read, which the call that gave
    /// it raises as `pattern_unsupported`.
    pub fn know_sitemap_rules(&self, rules: &[SitemapRule]) -> Result<(), UnsupportedPattern> {
        let json = serde_json::to_string(rules).expect("invariant: rules encode as JSON");
        if self.known().contains_key(&json) {
            return Ok(());
        }
        let compiled = Arc::new(Rules::of(rules)?);
        self.known().insert(json, compiled);
        Ok(())
    }

    /// The rules `given`, a sitemap's as the run file keeps them, compiled:
    /// those kept, or compiled now and counted on `F3.compilations.sitemap`
    /// (ADR 0140) when the seed that gave them was never known.
    ///
    /// # Errors
    ///
    /// When `given` is no rules' JSON.
    pub(crate) fn sitemap_rules(
        &self,
        given: &str,
        work: &CountedWork,
    ) -> rusqlite::Result<Arc<Rules>> {
        if let Some(rules) = self.known().get(given) {
            return Ok(Arc::clone(rules));
        }
        let rules: Vec<SitemapRule> = serde_json::from_str(given).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        for _ in &rules {
            work.count(Row::SitemapCompilations);
        }
        let compiled = Arc::new(Rules::of(&rules).unwrap_or_else(|_| Rules::none()));
        self.known().insert(given.to_owned(), Arc::clone(&compiled));
        Ok(compiled)
    }

    fn known(&self) -> MutexGuard<'_, HashMap<String, Arc<Rules>>> {
        self.sitemap_rules.lock()
    }
}

/// A sitemap seed's rules, compiled: each a URL pattern and the Label it
/// gives the entries it matches.
#[derive(Clone, Debug)]
pub(crate) struct Rules {
    compiled: Vec<(UrlPattern, String)>,
}

impl Rules {
    /// `rules`, compiled.
    ///
    /// # Errors
    ///
    /// The first pattern the matcher cannot read, which the call that gave
    /// it raises as `pattern_unsupported`.
    pub(crate) fn of(rules: &[SitemapRule]) -> Result<Self, UnsupportedPattern> {
        let compiled = rules
            .iter()
            .map(|rule| Ok((compile_link_pattern(&rule.pattern)?, rule.label.clone())))
            .collect::<Result<_, UnsupportedPattern>>()?;
        Ok(Self { compiled })
    }

    /// No rule: every entry is `no_rule`.
    pub(crate) const fn none() -> Self {
        Self {
            compiled: Vec::new(),
        }
    }

    /// The Label of the first rule whose pattern matches `url`, if any.
    pub(crate) fn label_of(&self, url: &Url) -> Option<&str> {
        self.compiled
            .iter()
            .find(|(pattern, _)| pattern.matches(url.as_str()))
            .map(|(_, label)| label.as_str())
    }
}

/// The rules of every sitemap the run file `connection` holds, as their
/// seeds gave them, each once; none in a run file with no sitemap table.
///
/// # Errors
///
/// When the run file cannot be read.
fn kept_rules(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    if !has_table(connection, "sitemaps")? {
        return Ok(Vec::new());
    }
    connection
        .prepare_cached("SELECT DISTINCT rules FROM sitemaps")?
        .query_map([], |row| row.get(0))?
        .collect()
}
