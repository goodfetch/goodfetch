//! What an attempt stages (ADRs 0003, 0093, 0103 and 0106): a handler's
//! enqueues, the Records it pushes, once checked, the seeds it adds
//! through its `ctx.run` and the Key-value store writes it makes through it
//! are staged with its attempt while its lease holds, and commit in the one
//! write that commits the Records of its answer and its work item's
//! success, or are discarded once it ends any other way, so
//! a failed, retried or escalated attempt leaves no stray link, seed or key.
//! Beside them it keeps how its run's document was fetched, the tier and
//! the encoding, which the Provenance of each Record it commits names
//! (ADR 0123); a run that restages, an escalation or a sample's browser
//! run, records its own.
//! Nothing staged reaches the run file before that commit, so a crash
//! between the staging and the commit leaves the Frontier as the last
//! commit left it.
//!
//! Each staged enqueue is answered as the Frontier will admit it: its
//! admission runs once, on the run file as it stands, inside a savepoint
//! that is then rolled back, against what the attempt's earlier
//! admissions did, which the Frontier's `Staged` keeps beside the entry,
//! so a link the attempt already enqueued is a `duplicate` and the bounds
//! count what the attempt staged; a rule an earlier admission of the
//! attempt would teach is learned at the commit. Its added requests'
//! positions, which are their IDs, are reserved in the run file at once,
//! and what it decided is kept: each candidate whose judgement wrote to
//! the run file, keyed, which is each request it answered `added`, each a
//! bound refused and each a learned rule merged or refused, and each
//! request a link reached again (ADR 0035). The commit applies those
//! decisions in order and runs no staged admission again (#2245, closing
//! #2069): it adds each request at the ID its enqueue answered, and
//! counts or records each such refusal, through the part of the
//! candidate's admission that needs the Run's state. Every other
//! candidate, a plain duplicate or one out of the scope among them, wrote
//! nothing and is not judged again. A request another attempt's commit
//! added meanwhile, or a rule learned since refuses, is not added, and the
//! outcome of the commit names its ID, with why; a discarded attempt
//! leaves a gap among the IDs. An attempt stages at most
//! `crawl.max_staged_enqueues` admissions: one more fails with
//! `staging_full`.
//! An admission an attempt leaves to its commit ([`Staging::defer`]), as
//! a code-free attempt's links, keyed on its page's task, is answered to
//! nobody: it reserves no position, rides its attempt's outcome and runs
//! the first time at the commit, in the outcome's one job, which keys each
//! work item it adds as the crawl's gate does (ADR 0138).
//!
//! While a declared Effect's body runs in an attempt, a call that would
//! stage an output with it fails with `effect_staging_refused` (ADR 0106).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_dataset::{Checked, StagedRecords};
use goodfetch_engine::CallError;
use goodfetch_engine::admission::Keys;
use goodfetch_engine::settings::catalog_default;
use goodfetch_engine::staging::{AttemptWrites, StagedKey, StagedWrite, Unstaged};
use goodfetch_frontier::ParsedUrl;
use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::foxhound::crawl::PushedRecord;
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_MAX_STAGED_ENQUEUES, EFFECT_STAGING_REFUSED, STAGING_FULL,
    StagingFullDetails,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::outcomes::NotAddedAtCommit;
use goodfetch_protocol::foxhound::provenance::RobotsTxtMark;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::run::CrawlRequestRef;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::work_items::{AttemptKey, Changed, Decided, Fetched, FieldsRead, Positions};

/// An admission through the Frontier that an attempt left to its commit
/// ([`Staging::defer`]), which runs it the first time: it answers the
/// requests it added there through a link suspected a trap, each with its
/// URL.
type Deferred = Box<
    dyn Fn(&Connection, &mut Positions) -> rusqlite::Result<Vec<(String, String)>> + Send + Sync,
>;

/// What a staged call answers inside its write: `None` once its attempt
/// ended, else its answer or the call's own refusal.
pub(crate) type Answered<T> = rusqlite::Result<Option<Result<T, CallError>>>;

/// What an attempt's commit does of one admission staged with it.
enum AtCommit {
    /// Applies what its staging decided, in order: the admission was
    /// answered when staged, and is not run again (#2245).
    Apply(Vec<Decided>),
    /// Runs it, the first time.
    Run(Deferred),
}

/// One staged admission, with the position it gave each URL it added.
struct Admitted {
    at_commit: AtCommit,
    positions: BTreeMap<String, u64>,
}

/// The page an attempt's live handler is currently running on, read by
/// `crawl_request.kept_response` and `crawl_request.kept_responses` (ADR 0110).
#[derive(Clone)]
pub(crate) struct ActivePage {
    pub(crate) page_id: PageId,
    pub(crate) tier: FetchTier,
    pub(crate) label: String,
    pub(crate) keeps_responses: bool,
    pub(crate) ended: watch::Receiver<bool>,
}

/// What one attempt staged so far.
struct Entry {
    /// The crawl request the attempt serves.
    request: Arc<CrawlRequestRef>,
    /// The parsed form of `request.url`, carried for `enqueue` and
    /// `enqueueLinks` without re-parsing (#5017).
    url: Option<ParsedUrl>,
    admitted: Vec<Admitted>,
    /// What its admissions did beside the run file, the Frontier
    /// identities of the requests they added among it, which its later
    /// admissions read.
    staged: Arc<goodfetch_frontier::Staged>,
    /// The requests its admissions added through a link suspected a trap,
    /// each with its URL, as they answered when staged.
    suspected: Vec<(String, String)>,
    records: Checked,
    /// Per-staged-Record field evidence, 1:1 with `records.records()`: `Some`
    /// for Records staged by a code-free extract, `None` for handler pushes
    /// (ADR 0123, #4898).
    record_fields: Vec<Option<FieldsRead>>,
    writes: Vec<StagedWrite>,
    fetched: Fetched,
    /// How many declared Effects' bodies run in it.
    effects: u32,
    /// The page this attempt's handler is currently running on, if any.
    active_page: Option<(ActivePage, watch::Sender<bool>)>,
}

impl Entry {
    fn new(request: Arc<CrawlRequestRef>, url: Option<ParsedUrl>) -> Self {
        Self {
            request,
            url,
            admitted: Vec::new(),
            staged: Arc::default(),
            suspected: Vec::new(),
            records: Checked::default(),
            record_fields: Vec::new(),
            writes: Vec::new(),
            fetched: Fetched::default(),
            effects: 0,
            active_page: None,
        }
    }
}

/// The `fix` of `effect_staging_refused`.
const STAGE_AFTER: &str = "Stage it after the `effect` declaration returns, from the output its body returned: a re-run that finds the Effect in the Effect journal does not run the body again.";

/// Maximum ended-attempt reasons retained per crawl so memory stays bounded.
const MAX_ENDED_REASONS: usize = 4096;

#[derive(Default)]
struct EndedReasons {
    by_attempt: HashMap<AttemptKey<String>, &'static str>,
    order: std::collections::VecDeque<AttemptKey<String>>,
}

impl EndedReasons {
    fn record(&mut self, key: AttemptKey<String>, reason: &'static str) {
        if let Some(existing) = self.by_attempt.get_mut(&key) {
            // Keep a specific ending reason rather than overwriting it with a
            // generic release/drop fallback.
            if matches!(*existing, "released" | "ended") {
                *existing = reason;
            }
            return;
        }
        self.by_attempt.insert(key.clone(), reason);
        self.order.push_back(key);
        while self.order.len() > MAX_ENDED_REASONS {
            if let Some(oldest) = self.order.pop_front() {
                self.by_attempt.remove(&oldest);
            }
        }
    }

    fn clear(&mut self, key: &AttemptKey<String>) {
        self.by_attempt.remove(key);
    }

    fn get(&self, key: &AttemptKey<String>) -> &'static str {
        self.by_attempt.get(key).copied().unwrap_or("ended")
    }
}

/// The staging of every attempt of one crawl that holds its lease, by its
/// work item and lease epoch, each staging at most `max` admissions
/// (`crawl.max_staged_enqueues`), and the work items that declared an
/// Effect in this engine, which outlive their attempts.
#[derive(Clone)]
pub(crate) struct Staging {
    entries: Arc<Mutex<HashMap<AttemptKey<String>, Entry>>>,
    ended_reasons: Arc<Mutex<EndedReasons>>,
    declaring: Arc<Mutex<HashSet<String>>>,
    max: u64,
}

impl Default for Staging {
    /// A staging under `crawl.max_staged_enqueues`'s default.
    fn default() -> Self {
        Self::bounded(catalog_default(&CRAWL_MAX_STAGED_ENQUEUES))
    }
}

/// What an attempt staged so far, as a sample comparison weighs it (ADR
/// 0103): the Records it pushed, in order, and the Frontier identities of
/// the requests it added.
#[derive(Clone, Debug, Default)]
pub(crate) struct SoFar {
    pub(crate) records: Checked,
    pub(crate) enqueues: BTreeSet<String>,
}

/// A request an attempt added through a link suspected a trap, as its
/// commit kept it marked (ADR 0035).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Marked {
    /// Its crawl request's ID.
    pub(crate) id: String,
    /// Its URL.
    pub(crate) url: String,
    /// How it is marked.
    pub(crate) mark: goodfetch_frontier::trap_links::Mark,
}

/// What an attempt staged, set aside while another run of it stages.
pub(crate) struct SetAside(Entry);

impl SetAside {
    /// The Records the attempt pushed, in order, read where they are.
    pub(crate) fn records(&self) -> &[PushedRecord] {
        self.0.records.records()
    }

    /// Mutable access to the staged Records, rejections and drops for
    /// in-place `before_record_commit` Hook processing (ADRs 0103, 0104,
    /// 0140 F4).
    pub(crate) fn records_mut(&mut self) -> &mut Checked {
        &mut self.0.records
    }

    /// Takes the staged Records together with their 1:1 per-Record field
    /// evidence for in-place `before_record_commit` Hook processing without
    /// copying Record data (ADR 0104, ADR 0123, #4898).
    pub(crate) fn take_staged_with_fields(&mut self) -> (StagedRecords, Vec<Option<FieldsRead>>) {
        let staged = self.0.records.take_staged();
        let fields = std::mem::take(&mut self.0.record_fields);
        (staged, fields)
    }

    /// Restores the kept staged Records together with their 1:1 per-Record
    /// field evidence after `before_record_commit` Hook processing.
    pub(crate) fn restore_staged_with_fields(
        &mut self,
        staged: StagedRecords,
        fields: Vec<Option<FieldsRead>>,
    ) {
        debug_assert_eq!(staged.len(), fields.len());
        self.0.records.restore_staged(staged);
        self.0.record_fields = fields;
    }

    /// The Frontier identities of the requests the attempt staged.
    pub(crate) fn enqueues(&self) -> BTreeSet<String> {
        enqueues_of(&self.0.staged)
    }
}

/// What an attempt staged, taken out to commit.
#[derive(Default)]
pub(crate) struct Staged {
    admitted: Vec<Admitted>,
    suspected: Vec<(String, String)>,
    records: Checked,
    record_fields: Vec<Option<FieldsRead>>,
    writes: Vec<StagedWrite>,
    fetched: Fetched,
}

/// What a commit admitted of what its attempt staged: the Key-value store
/// writes to apply in the same transaction, in order, each request its
/// staging answered `added` that the commit did not add, each work item
/// it added keyed, in order, when it was given the gate's keys, and what
/// adding them changed of the crawl's requests by state.
pub(crate) struct Replayed<'a> {
    pub(crate) writes: &'a [StagedWrite],
    pub(crate) not_added: Vec<NotAddedAtCommit>,
    pub(crate) keyed: Vec<crate::work_items::KeyedAdd>,
    pub(crate) changed: Changed,
}

impl Staged {
    /// Applies what each staged admission decided, in order, in
    /// `connection`'s transaction, adding each request its staging
    /// answered `added` at the position it answered and counting or
    /// recording each refusal that writes, and answers the Key-value store
    /// writes, in order, to apply in it too, with each request it did not
    /// add. No staged admission runs again (#2245): the whole of an
    /// attempt's admission work at its commit is in here, which
    /// `F3.prepares` reads: a function of its own, never inlined, so that
    /// `xtask counts`' Callgrind run can name it (ADR 0140).
    ///
    /// Each work item it adds is keyed under `keys`, when given, as it is
    /// added (ADR 0138). An admission deferred to the commit
    /// ([`Staging::defer`]) adds its requests here for the first time,
    /// and those it adds through a link suspected a trap join the
    /// attempt's.
    #[inline(never)]
    pub(crate) fn admit(
        &mut self,
        connection: &Connection,
        keys: Option<Keys>,
    ) -> rusqlite::Result<Replayed<'_>> {
        let mut positions = Positions::committing(connection, keys)?;
        let mut not_added = Vec::new();
        for staged in &self.admitted {
            positions.keeping(staged.positions.clone());
            match &staged.at_commit {
                AtCommit::Apply(decided) => {
                    let mut router = None;
                    for decided in decided {
                        if router.is_none() {
                            router = decided.partition_router();
                        }
                        decided.apply(connection, &mut positions)?;
                    }
                    positions.flush_forwarded(router);
                }
                AtCommit::Run(deferred) => {
                    self.suspected.extend(deferred(connection, &mut positions)?);
                }
            }
            not_added.extend(positions.not_added());
        }
        let mut changed = Changed::default();
        let keyed = changed.adds(&mut positions);
        Ok(Replayed {
            writes: &self.writes,
            not_added,
            keyed,
            changed,
        })
    }

    /// The requests the attempt added through a link suspected a trap,
    /// each with its URL and the mark `connection`'s transaction holds for
    /// it once [`Staged::admit`] ran in it: a request another commit added
    /// first, or one a later link the attempt staged cleared, is left out
    /// (ADR 0035).
    ///
    /// # Errors
    ///
    /// The run state's.
    pub(crate) fn suspected(&self, connection: &Connection) -> rusqlite::Result<Vec<Marked>> {
        let mut kept = Vec::new();
        for (id, url) in &self.suspected {
            if let Some(mark) = goodfetch_frontier::trap_links::suspected(connection, id)? {
                kept.push(Marked {
                    id: id.clone(),
                    url: url.clone(),
                    mark,
                });
            }
        }
        Ok(kept)
    }

    /// How the attempt's run fetched its document.
    pub(crate) fn fetched(&self) -> &Fetched {
        &self.fetched
    }

    /// The Records the attempt pushed, in order, together with each staged
    /// Record's scoped field evidence (1:1 with `records.records()`).
    pub(crate) fn into_records(self) -> (Checked, Vec<Option<FieldsRead>>) {
        (self.records, self.record_fields)
    }

    /// The staged Records held in this attempt's staging, read without
    /// committing (used by `crawl.run_handler`, ADR 0105).
    pub(crate) fn pushed_records(&self) -> &[PushedRecord] {
        self.records.records()
    }

    /// The staged Key-value store writes held in this attempt's staging, read
    /// without committing (used by `crawl.run_handler`, ADR 0105).
    pub(crate) fn staged_writes(&self) -> &[StagedWrite] {
        &self.writes
    }
}

impl std::fmt::Debug for Staging {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Staging")
            .field("attempts", &self.entries().len())
            .finish()
    }
}

impl Staging {
    /// A staging whose attempts each stage at most `max` admissions.
    pub(crate) fn bounded(max: u64) -> Self {
        Self {
            entries: Arc::default(),
            ended_reasons: Arc::default(),
            declaring: Arc::default(),
            max,
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<AttemptKey<String>, Entry>> {
        self.entries.lock()
    }

    fn ended_reasons(&self) -> MutexGuard<'_, EndedReasons> {
        self.ended_reasons.lock()
    }

    fn declaring(&self) -> MutexGuard<'_, HashSet<String>> {
        self.declaring.lock()
    }

    /// Why `(work_item, lease_epoch)` ended, once it left staging.
    pub(crate) fn ended_reason(&self, work_item: &str, lease_epoch: u64) -> &'static str {
        self.ended_reasons()
            .get(&AttemptKey::new(work_item.to_owned(), lease_epoch))
    }

    /// Whether `work_item` declared an Effect in one of its attempts so
    /// far: from its first declaration on, none of its requests is hedged
    /// or coalesced (ADRs 0040 and 0106).
    pub(crate) fn declares_effect(&self, work_item: &str) -> bool {
        self.declaring().contains(work_item)
    }

    /// Opens the staging of the attempt of `request` under `lease_epoch`,
    /// keeping its already-parsed `url` for staged admissions (#5017).
    pub(crate) fn open_with_url(
        &self,
        request: impl Into<Arc<CrawlRequestRef>>,
        url: Option<ParsedUrl>,
        lease_epoch: u64,
    ) {
        let request = request.into();
        let key = AttemptKey::new(request.id.clone(), lease_epoch);
        self.ended_reasons().clear(&key);
        self.entries().insert(key, Entry::new(request, url));
    }

    /// Returns the validated, parsed URL of the live attempt
    /// `(work_item, lease_epoch)`, if known (#5017).
    pub(crate) fn url(&self, work_item: &str, lease_epoch: u64) -> Option<ParsedUrl> {
        self.entries()
            .get(&AttemptKey::new(work_item.to_owned(), lease_epoch))
            .and_then(|entry| entry.url.clone())
    }

    /// Registers the active handler page for the attempt `(work_item, lease_epoch)`.
    pub(crate) fn set_active_page(
        &self,
        work_item: &str,
        lease_epoch: u64,
        page_id: PageId,
        tier: FetchTier,
        label: String,
        keeps_responses: bool,
    ) {
        let mut entries = self.entries();
        if let Some(entry) = entries.get_mut(&AttemptKey::new(work_item.to_owned(), lease_epoch)) {
            if let Some((_, prev)) = entry.active_page.take() {
                let _ = prev.send(true);
            }
            let (tx, rx) = watch::channel(false);
            entry.active_page = Some((
                ActivePage {
                    page_id,
                    tier,
                    label,
                    keeps_responses,
                    ended: rx,
                },
                tx,
            ));
        }
    }

    /// Clears the active handler page for `(work_item, lease_epoch)` and wakes
    /// any waiting `crawl_request.kept_response` call.
    pub(crate) fn clear_active_page(&self, work_item: &str, lease_epoch: u64) {
        let mut entries = self.entries();
        if let Some(entry) = entries.get_mut(&AttemptKey::new(work_item.to_owned(), lease_epoch))
            && let Some((_, tx)) = entry.active_page.take()
        {
            let _ = tx.send(true);
        }
    }

    /// Returns the active handler page of `(work_item, lease_epoch)`, if any.
    pub(crate) fn active_page(&self, work_item: &str, lease_epoch: u64) -> Option<ActivePage> {
        self.entries()
            .get(&AttemptKey::new(work_item.to_owned(), lease_epoch))
            .and_then(|entry| entry.active_page.as_ref().map(|(page, _)| page.clone()))
    }

    /// Discards what the attempt staged, as it ends without committing,
    /// and answers what it had staged; every later staging call of it
    /// fails with `attempt_ended`.
    pub(crate) fn discard(&self, work_item: &str, lease_epoch: u64) -> SoFar {
        self.discard_with_reason(work_item, lease_epoch, "released")
    }

    /// Discards what the attempt staged with a recorded `reason` surfaced in
    /// `attempt_ended`'s details (`{ reason }`, ADR 0093).
    pub(crate) fn discard_with_reason(
        &self,
        work_item: &str,
        lease_epoch: u64,
        reason: &'static str,
    ) -> SoFar {
        let key = AttemptKey::new(work_item.to_owned(), lease_epoch);
        self.ended_reasons().record(key.clone(), reason);
        self.entries()
            .remove(&key)
            .map(|entry| SoFar {
                enqueues: enqueues_of(&entry.staged),
                records: entry.records,
            })
            .unwrap_or_default()
    }

    /// Sets aside what `attempt` staged so far and stages anew, while a run
    /// whose staging is then discarded runs after it: a sample's
    /// `discovered_api` run, which needs the browser's run before it (ADR
    /// 0103), a sample's blocking-off browser run (issue 1637), or the
    /// Record stage's Hooks, which read its Records where they are (ADR
    /// 0104). Its robots.txt mark, which holds for its request's URL
    /// whatever the run, is kept on the fresh staging too. `None` once the
    /// attempt ended.
    pub(crate) fn set_aside(&self, attempt: AttemptKey<&str>) -> Option<SetAside> {
        let mut entries = self.entries();
        let entry = entries.get_mut(&attempt.owned())?;
        let request = Arc::clone(&entry.request);
        let url = entry.url.clone();
        let robots_txt = entry.fetched.robots_txt;
        let mut fresh = Entry::new(request, url);
        fresh.fetched.robots_txt = robots_txt;
        Some(SetAside(std::mem::replace(entry, fresh)))
    }

    /// Puts back what [`Staging::set_aside`] set aside, in place of what
    /// `attempt` staged since, which is discarded; nothing once the attempt
    /// ended.
    pub(crate) fn put_back(&self, attempt: AttemptKey<&str>, set_aside: SetAside) {
        if let Some(entry) = self.entries().get_mut(&attempt.owned()) {
            *entry = set_aside.0;
        }
    }

    /// How many Records `attempt` pushed into staging so far.
    pub(crate) fn record_count(&self, attempt: AttemptKey<&str>) -> usize {
        self.entries()
            .get(&attempt.owned())
            .map_or(0, |entry| entry.records.records().len())
    }

    /// Takes out what the attempt staged, to commit it; every later staging
    /// call of it fails with `attempt_ended`.
    pub(crate) fn take(&self, work_item: &str, lease_epoch: u64) -> Staged {
        let key = AttemptKey::new(work_item.to_owned(), lease_epoch);
        self.ended_reasons().record(key.clone(), "returned");
        self.entries()
            .remove(&key)
            .map(|entry| Staged {
                admitted: entry.admitted,
                suspected: entry.suspected,
                records: entry.records,
                record_fields: entry.record_fields,
                writes: entry.writes,
                fetched: entry.fetched,
            })
            .unwrap_or_default()
    }

    /// Notes how `attempt` fetched its run's document, in place of what an
    /// earlier run of it noted, its robots.txt mark, declared Purpose, and
    /// final URL kept unless `fetched` names one (and `site_preferences`
    /// replaced whenever a new tier records a response so escalation never
    /// leaks stale headers, while preserved on partial updates like
    /// `robots_txt_ignored`); nothing once the attempt ended.
    pub(crate) fn fetched(&self, attempt: AttemptKey<&str>, fetched: Fetched) {
        if let Some(entry) = self.entries().get_mut(&attempt.owned()) {
            let robots_txt = fetched.robots_txt.or(entry.fetched.robots_txt);
            let final_url = fetched.final_url.or_else(|| entry.fetched.final_url.take());
            let purpose = fetched.purpose.or(entry.fetched.purpose);
            let site_preferences = if fetched.tier.is_some() {
                fetched.site_preferences
            } else {
                fetched
                    .site_preferences
                    .or_else(|| entry.fetched.site_preferences.take())
            };
            entry.fetched = Fetched {
                robots_txt,
                purpose,
                site_preferences,
                final_url,
                ..fetched
            };
        }
    }

    /// Records the final post-redirect/post-navigation URL of `attempt` for
    /// useful-document yield deduplication (spec #4752).
    pub(crate) fn set_final_url(&self, attempt: AttemptKey<&str>, url: String) {
        if let Some(entry) = self.entries().get_mut(&attempt.owned()) {
            entry.fetched.final_url = Some(url);
        }
    }

    /// Notes that an admission `attempt` staged added `suspected`, each
    /// request with its URL, through links suspected traps, for the
    /// Provenance its commit writes; nothing once the attempt ended.
    pub(crate) fn suspected(
        &self,
        attempt: AttemptKey<&str>,
        suspected: impl IntoIterator<Item = (String, String)>,
    ) {
        if let Some(entry) = self.entries().get_mut(&attempt.owned()) {
            entry.suspected.extend(suspected);
        }
    }

    /// The robots.txt mark the attempt of `work_item` under `lease_epoch`
    /// noted, if any.
    pub(crate) fn robots_txt(&self, work_item: &str, lease_epoch: u64) -> Option<RobotsTxtMark> {
        self.entries()
            .get(&AttemptKey::new(work_item.to_owned(), lease_epoch))
            .and_then(|entry| entry.fetched.robots_txt)
    }

    /// Stages `records` with optional scoped field evidence `fields` attached
    /// to each accepted staged Record in `records` (ADR 0123, #4898).
    pub(crate) fn push_with_fields(
        &self,
        work_item: &str,
        lease_epoch: u64,
        records: Checked,
        fields: Option<FieldsRead>,
    ) -> Option<Result<(), CallError>> {
        let mut entries = self.entries();
        let entry = entries.get_mut(&AttemptKey::new(work_item.to_owned(), lease_epoch))?;
        if entry.effects > 0 {
            return Some(Err(refused_in_effect(AttemptKey::new(
                work_item,
                lease_epoch,
            ))));
        }
        let added = records.records().len();
        entry.records.append(records);
        match added {
            0 => {}
            1 => entry.record_fields.push(fields),
            count => {
                entry.record_fields.reserve(count);
                for _ in 1..count {
                    entry.record_fields.push(fields.clone());
                }
                entry.record_fields.push(fields);
            }
        }
        Some(Ok(()))
    }

    /// Stages `admission` with the attempt of `work_item` under
    /// `lease_epoch`, inside the write of `connection`, and answers what it
    /// answers there after the attempt's earlier admissions, which it reads
    /// from what they did beside the run file, the run file left as it was
    /// but for the positions it reserves. It runs this once: what it
    /// decided is kept for the attempt's commit to apply. An admission
    /// that answers the attempt ended or a refusal of its own is not
    /// staged; one past the attempt's `crawl.max_staged_enqueues` fails
    /// with `staging_full`.
    pub(crate) fn admit<T>(
        &self,
        connection: &Connection,
        work_item: &str,
        lease_epoch: u64,
        admission: impl FnOnce(&Connection, &mut Positions) -> Answered<T>,
    ) -> Answered<T> {
        let key = AttemptKey::new(work_item.to_owned(), lease_epoch);
        let earlier = match self.entries().get(&key) {
            None => return Ok(None),
            Some(entry) if entry.effects > 0 => {
                return Ok(Some(Err(refused_in_effect(key.borrowed()))));
            }
            Some(entry) if u64::try_from(entry.admitted.len()).unwrap_or(u64::MAX) >= self.max => {
                return Ok(Some(Err(full(key.borrowed(), self.max))));
            }
            Some(entry) => Arc::clone(&entry.staged),
        };
        let mut positions = Positions::staging(connection, earlier)?;
        connection
            .prepare_cached("SAVEPOINT staging")?
            .execute([])?;
        let answered = admission(connection, &mut positions);
        connection
            .prepare_cached("ROLLBACK TO staging")?
            .execute([])?;
        connection.prepare_cached("RELEASE staging")?.execute([])?;
        let answered = answered?;
        if !matches!(answered, Some(Ok(_))) {
            return Ok(answered);
        }
        let (decided, positions, now) = positions.finish_staging(connection)?;
        let admitted = Admitted {
            at_commit: AtCommit::Apply(decided),
            positions,
        };
        match self.entries().get_mut(&key) {
            Some(entry) if entry.effects > 0 => {
                return Ok(Some(Err(refused_in_effect(key.borrowed()))));
            }
            Some(entry) => {
                entry.admitted.push(admitted);
                Arc::make_mut(&mut entry.staged).absorb(now);
            }
            None => return Ok(None),
        }
        Ok(answered)
    }
}

impl Staging {
    /// Stages `admission` with the attempt of `work_item` under
    /// `lease_epoch` unrun, for its commit to run, the first time, in the
    /// same write: a code-free attempt's links, which nothing reads before
    /// its outcome, cost no write of their own (ADR 0138). `admission`
    /// answers there the requests it added through a link suspected a
    /// trap, each with its URL. `None` once the attempt ended; refused as
    /// [`Staging::admit`] refuses one during a declared Effect or past
    /// `crawl.max_staged_enqueues`.
    pub(crate) fn defer(
        &self,
        work_item: &str,
        lease_epoch: u64,
        admission: impl Fn(&Connection, &mut Positions) -> rusqlite::Result<Vec<(String, String)>>
        + Send
        + Sync
        + 'static,
    ) -> Option<Result<(), CallError>> {
        let mut entries = self.entries();
        let entry = entries.get_mut(&AttemptKey::new(work_item.to_owned(), lease_epoch))?;
        let attempt = AttemptKey::new(work_item, lease_epoch);
        if entry.effects > 0 {
            return Some(Err(refused_in_effect(attempt)));
        }
        if u64::try_from(entry.admitted.len()).unwrap_or(u64::MAX) >= self.max {
            return Some(Err(full(attempt, self.max)));
        }
        entry.admitted.push(Admitted {
            at_commit: AtCommit::Run(Box::new(admission)),
            positions: BTreeMap::new(),
        });
        Some(Ok(()))
    }
}

/// The Frontier identities of the requests `staged`'s admissions added.
fn enqueues_of(staged: &goodfetch_frontier::Staged) -> BTreeSet<String> {
    staged.identities().map(str::to_owned).collect()
}

/// `staging_full` for a call of `attempt`, which staged `max` admissions.
fn full(attempt: AttemptKey<&str>, max: u64) -> CallError {
    let AttemptKey {
        work_item,
        lease_epoch,
    } = attempt;
    CallError::new(
        &STAGING_FULL,
        format!(
            "Attempt {lease_epoch} of crawl request `{work_item}` already staged {max} admissions, as many as `{}` lets one attempt stage, so nothing more was staged with it.",
            CRAWL_MAX_STAGED_ENQUEUES.name
        ),
        &StagingFullDetails {
            limit: CRAWL_MAX_STAGED_ENQUEUES.name.to_owned(),
            max,
        },
    )
}

/// `effect_staging_refused` for a call of `attempt`.
fn refused_in_effect(attempt: AttemptKey<&str>) -> CallError {
    let (message, details) = in_effect(attempt);
    CallError::new(&EFFECT_STAGING_REFUSED, message, &details)
}

fn in_effect(attempt: AttemptKey<&str>) -> (String, Map<String, Value>) {
    let AttemptKey {
        work_item,
        lease_epoch,
    } = attempt;
    let message = format!(
        "Attempt {lease_epoch} of crawl request `{work_item}` runs a declared Effect's body, so nothing was staged with it."
    );
    let Value::Object(details) = json!({ "fix": STAGE_AFTER }) else {
        unreachable!("invariant: a JSON object literal is an object")
    };
    (message, details)
}

fn unstaged(
    code: &'static ErrorCodeDefinition,
    message: String,
    details: Map<String, Value>,
) -> Unstaged {
    Unstaged {
        code,
        message,
        details,
    }
}

/// `attempt_ended` for a write through `attempt`, which is not staging.
fn ended(attempt: AttemptKey<&str>, reason: &'static str) -> Unstaged {
    let AttemptKey {
        work_item,
        lease_epoch,
    } = attempt;
    let Value::Object(details) = json!({
        "crawl_request_id": work_item,
        "reason": reason,
    }) else {
        unreachable!("invariant: a JSON object literal is an object")
    };
    unstaged(
        &ATTEMPT_ENDED,
        format!(
            "Attempt {lease_epoch} of crawl request `{work_item}` already ended ({reason}), so nothing was written to the Key-value store."
        ),
        details,
    )
}

/// What `writes` leave `key` holding, last write winning.
fn last_of(writes: &[StagedWrite], key: &str) -> StagedKey {
    writes
        .iter()
        .rev()
        .find(|write| write.key() == key)
        .map_or(StagedKey::Untouched, StagedWrite::staged)
}

impl AttemptWrites for Staging {
    fn stage(
        &self,
        crawl_request_id: &str,
        lease_epoch: u64,
        write: StagedWrite,
    ) -> Result<StagedKey, Unstaged> {
        let attempt = AttemptKey::new(crawl_request_id, lease_epoch);
        {
            let mut entries = self.entries();
            if let Some(entry) = entries.get_mut(&attempt.owned()) {
                if entry.effects > 0 {
                    let (message, details) = in_effect(attempt);
                    return Err(unstaged(&EFFECT_STAGING_REFUSED, message, details));
                }
                let before = last_of(&entry.writes, write.key());
                entry.writes.push(write);
                return Ok(before);
            }
        }
        Err(ended(
            attempt,
            self.ended_reason(crawl_request_id, lease_epoch),
        ))
    }

    fn staged(
        &self,
        crawl_request_id: &str,
        lease_epoch: u64,
        key: &str,
    ) -> Result<StagedKey, Unstaged> {
        let attempt = AttemptKey::new(crawl_request_id, lease_epoch);
        let found = self
            .entries()
            .get(&attempt.owned())
            .map(|entry| last_of(&entry.writes, key));
        found.ok_or_else(|| ended(attempt, self.ended_reason(crawl_request_id, lease_epoch)))
    }

    fn begin_effect(
        &self,
        crawl_request_id: &str,
        lease_epoch: u64,
    ) -> Result<CrawlRequestRef, Unstaged> {
        let attempt = AttemptKey::new(crawl_request_id, lease_epoch);
        let found = self.entries().get_mut(&attempt.owned()).map(|entry| {
            entry.effects += 1;
            (*entry.request).clone()
        });
        let request = found
            .ok_or_else(|| ended(attempt, self.ended_reason(crawl_request_id, lease_epoch)))?;
        self.declaring().insert(crawl_request_id.to_owned());
        Ok(request)
    }

    fn end_effect(&self, crawl_request_id: &str, lease_epoch: u64) {
        if let Some(entry) = self
            .entries()
            .get_mut(&AttemptKey::new(crawl_request_id.to_owned(), lease_epoch))
        {
            entry.effects = entry.effects.saturating_sub(1);
        }
    }

    fn holds(&self, crawl_request_id: &str, lease_epoch: u64) -> bool {
        self.entries()
            .contains_key(&AttemptKey::new(crawl_request_id.to_owned(), lease_epoch))
    }
}

#[cfg(test)]
mod tests;
