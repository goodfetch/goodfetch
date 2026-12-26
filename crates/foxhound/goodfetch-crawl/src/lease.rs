//! A work item's lease (ADRs 0003 and 0087): the right of one attempt to
//! commit its outputs, numbered by an epoch that only goes up, granted for
//! the handler's timeout plus a margin and renewed only by lengthening.
//! Whether it still holds is a pure function of the `Clock`'s monotonic
//! reading (ADR 0059). While its attempt runs, the engine holds it as a
//! [`WorkItemLease`]: the attempt waits on it, it backs the page's
//! [`LeaseCheck`] once a handler gets its page, and an attempt's commit
//! passes through it, so a commit after its end is refused with
//! `lease_lost` and the run file's later lease of the work item fences it
//! too. Foxhound's: a Collie page has no work item.
//!
//! Each transition of the run fencing model (ADR 0060) is a `tracing`
//! event under [`TARGET`], its fields the model's variables: `transition`
//! (`grant`, `renew`, `expire`, `release`, `commit` or `refuse_commit`),
//! `run_id`, `run_epoch`, `work_item`, `lease_epoch`, `now` and
//! `expires_at` (milliseconds of the monotonic clock since the Run's
//! delivery began), and a refused commit's `reason` (`lease_lost`, or
//! `run_epoch` when a later writer holds the run file).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::CountedWork;
use goodfetch_dataset::Datasets;
use goodfetch_engine::CallError;
use goodfetch_engine::admission::Keys;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::{Deadline, Enclosing};
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::{RunState, RunStateError};
use goodfetch_protocol::connection::EnclosingCall;
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_REQUEST_HANDLE, CrawlRequest, TIMEOUT_HANDLER,
};
use goodfetch_protocol::foxhound::provenance::RobotsTxtMark;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::run::CrawlRequestRef;
use tokio::sync::watch;
use tokio::time::Instant;

pub(crate) use crate::staging::SoFar;
use crate::staging::{SetAside, Staging};
use crate::work_items::{self, AttemptKey, Changed, CleanUpRules, Fetched};

/// The `tracing` target of the run fencing model's transitions.
pub(crate) const TARGET: &str = "goodfetch::lease";

/// How often a permit's wait renews its lease, as a share of its length.
const RENEWALS_PER_LENGTH: u32 = 4;

/// One attempt's lease of a work item, as a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lease {
    epoch: u64,
    expires_at: Instant,
}

impl Lease {
    /// The lease of epoch `epoch`, granted at `now` for `length`.
    pub(crate) fn granted(epoch: u64, now: Instant, length: Duration) -> Self {
        Self {
            epoch,
            expires_at: now + length,
        }
    }

    /// Its epoch.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// When it ends.
    pub(crate) fn expires_at(&self) -> Instant {
        self.expires_at
    }

    /// Whether it still holds at `now`.
    pub(crate) fn holds_at(&self, now: Instant) -> bool {
        now < self.expires_at
    }

    /// Renews it at `now` for `length`: a renewal never shortens it, and
    /// never revives one that ended.
    #[must_use]
    pub(crate) fn renewed(self, now: Instant, length: Duration) -> Self {
        if !self.holds_at(now) {
            return self;
        }
        Self {
            expires_at: self.expires_at.max(now + length),
            ..self
        }
    }
}

/// Where a Run's leases are granted: its clock, and what each transition
/// it traces names.
#[derive(Clone, Debug)]
pub(crate) struct Leases {
    clock: Clock,
    origin: Instant,
    run_id: Arc<str>,
    run_epoch: u64,
    staging: Staging,
    work: CountedWork,
    datasets: Datasets,
    /// How each work item a commit adds is keyed, as the crawl's gate
    /// keys it; `None` leaves them for the delivery to key.
    keys: Option<Keys>,
    /// The Clean-up rules the Run holds to, which its first commit that
    /// keeps Records reads for every one after it.
    clean_up_rules: CleanUpRules,
    /// The Run's `timeout.handler`, which each handler call sent under a
    /// lease waits under.
    handler_timeout: Arc<Deadline>,
    /// Optional fixed-for-run useful-document yield policy; `None` when disabled.
    yield_policy: Option<Arc<crate::yield_check::YieldPolicy>>,
}

impl Leases {
    /// The leases of the Run `run_id` under run epoch `run_epoch`, whose
    /// traced times count from now.
    pub(crate) fn new(clock: Clock, run_id: &str, run_epoch: u64) -> Self {
        Self {
            origin: clock.now(),
            clock,
            run_id: Arc::from(run_id),
            run_epoch,
            staging: Staging::default(),
            work: CountedWork::default(),
            datasets: Datasets::default(),
            keys: None,
            clean_up_rules: CleanUpRules::default(),
            handler_timeout: Arc::new(Deadline::declared(&TIMEOUT_HANDLER)),
            yield_policy: None,
        }
    }

    /// Attaches the Run's optional useful-document yield policy (spec #4752).
    #[must_use]
    pub(crate) fn with_yield_policy(
        mut self,
        policy: Option<crate::yield_check::YieldPolicy>,
    ) -> Self {
        self.yield_policy = policy.map(Arc::new);
        self
    }

    /// The same, each handler call sent under a lease waiting under
    /// `timeout`, the Run's `timeout.handler` as its settings resolved it
    /// once; the setting's declared default otherwise.
    #[must_use]
    pub(crate) fn handled_under(mut self, timeout: Deadline) -> Self {
        self.handler_timeout = Arc::new(timeout);
        self
    }

    /// The same, each commit keying the work items it adds under `keys`,
    /// the crawl's gate's, as it adds them (ADR 0138).
    #[must_use]
    pub(crate) fn keyed_by(mut self, keys: Keys) -> Self {
        self.keys = Some(keys);
        self
    }

    /// Updates the Clean-up rules digest stamped on subsequent Records'
    /// Provenance after a Safe-point switch (ADR 0139).
    pub(crate) fn set_clean_up_rules(&self, digest: Option<String>) {
        self.clean_up_rules.set(digest);
    }

    /// The same, each commit's Records counting their work on `work`
    /// (ADR 0140).
    #[must_use]
    pub(crate) fn counting_on(mut self, work: CountedWork) -> Self {
        self.work = work;
        self
    }

    /// The same, each attempt staging its outputs in `staging` while its
    /// lease holds (ADR 0093).
    #[must_use]
    pub(crate) fn staging_in(mut self, staging: Staging) -> Self {
        self.staging = staging;
        self
    }

    /// The same, each commit reading its crawl's Dataset settings
    /// (`keeps_records`, `indexes_records`) from `datasets`, built once as
    /// the crawl opened (ADR 0138).
    #[must_use]
    pub(crate) fn checking_against(mut self, datasets: Datasets) -> Self {
        self.datasets = datasets;
        self
    }

    /// Grants the lease of epoch `lease_epoch` on `request`, keeping its
    /// already-parsed `url` in staging for the attempt (#5017).
    pub(crate) fn grant_with_url(
        &self,
        request: CrawlRequestRef,
        url: Option<goodfetch_frontier::ParsedUrl>,
        lease_epoch: u64,
        length: Duration,
    ) -> WorkItemLease {
        let lease = Lease::granted(lease_epoch, self.clock.now(), length);
        let request = Arc::new(request);
        self.staging
            .open_with_url(Arc::clone(&request), url.clone(), lease_epoch);
        let (state, _) = watch::channel(Held {
            lease,
            released: false,
            expired: false,
            permit_waits: 0,
        });
        let granted = WorkItemLease(Arc::new(Shared {
            leases: self.clone(),
            request,
            url,
            length,
            state,
            handler: watch::Sender::new(None),
        }));
        granted.trace("grant", &lease, None);
        granted
    }
}

/// The [`CrawlRequestRef`] of a leased [`CrawlRequest`].
pub(crate) fn request_ref(request: &CrawlRequest) -> CrawlRequestRef {
    CrawlRequestRef {
        id: request.id.clone(),
        url: request.url.clone(),
        label: request.label.clone(),
    }
}

/// An attempt's lease while the attempt runs, which any of its tasks may
/// clone.
#[derive(Clone, Debug)]
pub(crate) struct WorkItemLease(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    leases: Leases,
    request: Arc<CrawlRequestRef>,
    /// Validated, parsed URL of `request`, preserved across restaging (#5017).
    url: Option<goodfetch_frontier::ParsedUrl>,
    /// How long it was granted for, which each renewal grants again.
    length: Duration,
    state: watch::Sender<Held>,
    /// The end of the handler call last sent under it, which encloses the
    /// calls its handler makes (ADR 0080), built once as it is sent.
    handler: watch::Sender<Option<Enclosing>>,
}

impl Drop for Shared {
    /// What its attempt staged and never committed goes with it.
    fn drop(&mut self) {
        let epoch = self.state.borrow().lease.epoch();
        self.leases.staging.discard(&self.request.id, epoch);
    }
}

#[derive(Clone, Copy, Debug)]
struct Held {
    lease: Lease,
    released: bool,
    /// Whether its end was traced.
    expired: bool,
    /// How many excluded waits (navigation-gate permit waits and Human pauses)
    /// are under way, which its handler's time does not count (ADRs 0092, 0093).
    permit_waits: u32,
}

/// What an attempt's commit committed, for its caller to finish.
#[derive(Debug, Default)]
pub(crate) struct Committed {
    /// The kept files of the Run's folder the staged Key-value store
    /// writes took out, which the caller forgets.
    pub(crate) files: Vec<String>,
    /// The requests the attempt added through a link suspected a trap and
    /// kept marked, each with its URL and mark, whose `trap_link_suspected`
    /// Provenance entries the caller writes (ADR 0035).
    pub(crate) suspected: Vec<crate::staging::Marked>,
    /// Each work item it added, keyed as it was added, in order, as its
    /// first lease takes it, for the delivery to offer its domain's queue
    /// (ADR 0138) and lease without reading the run file, whose readers do
    /// not see it before its batch is in the file (ADR 0142).
    pub(crate) keyed: Vec<work_items::Leased>,
    /// Accepted row bytes written by this attempt commit (Records, inline
    /// staged Key-value store writes, and accepted admitted work items),
    /// counted once at the commit boundary for `run_state.batch.bytes`.
    pub(crate) bytes: u64,
}

/// What an attempt's commit writes, taken from its lease while it held
/// ([`WorkItemLease::committing`]), for one write of run state to run.
pub(crate) struct Commit {
    work_item: String,
    epoch: u64,
    staging: Staging,
    counted_work: CountedWork,
    declared: Datasets,
    keys: Option<Keys>,
    masks: Masks,
    clean_up_rules: CleanUpRules,
    yield_policy: Option<Arc<crate::yield_check::YieldPolicy>>,
    folder: std::path::PathBuf,
    ended_at: SystemTime,
}

impl Commit {
    /// The work item ID this commit belongs to.
    pub(crate) fn work_item(&self) -> &str {
        &self.work_item
    }

    /// Writes it in `connection`'s transaction: `None` when the run file no
    /// longer holds its lease, or what it committed, which `changed` counts
    /// among the crawl's requests by state.
    ///
    /// # Errors
    ///
    /// The run state's.
    pub(crate) fn write(
        self,
        connection: &rusqlite::Connection,
        changed: &mut Changed,
    ) -> rusqlite::Result<Option<Committed>> {
        let Self {
            work_item,
            epoch,
            staging,
            counted_work,
            declared,
            keys,
            masks,
            clean_up_rules,
            yield_policy,
            folder,
            ended_at,
        } = self;
        let mut staged = staging.take(&work_item, epoch);
        if work_items::attempt(connection, AttemptKey::new(&work_item, epoch))?.is_none() {
            return Ok(None);
        }
        let replayed = staged.admit(connection, keys)?;
        let (writes, not_added, keyed) = (replayed.writes, replayed.not_added, replayed.keyed);
        changed.and(replayed.changed);
        let files = goodfetch_engine::key_value_store::apply(connection, &folder, writes)?;
        let kv_bytes = staged_write_bytes(writes);
        let suspected = staged.suspected(connection)?;
        let fetched = staged.fetched().clone();
        let (mut records, record_fields) = staged.into_records();
        let committed = work_items::Committed {
            records: &mut records,
            fetched: &fetched,
            record_fields: &record_fields,
            masks: &masks,
            ended_at,
            not_added: &not_added,
            work: &counted_work,
            keeps_records: declared.keeps_records(),
            indexes_records: declared.indexes_records(),
            clean_up_rules: &clean_up_rules,
            yield_policy: yield_policy.as_deref(),
        };
        let Some(record_bytes) =
            work_items::commit_counting(connection, &work_item, epoch, committed, changed)?
        else {
            return Ok(None);
        };
        let keyed = work_items::leasable_added(connection, &keyed)?;
        let bytes = record_bytes
            .saturating_add(kv_bytes)
            .saturating_add(leasable_bytes(&keyed));
        Ok(Some(Committed {
            files,
            suspected,
            keyed,
            bytes,
        }))
    }
}

/// Zero-allocation byte counter implementing [`std::io::Write`] for measuring
/// encoded JSON byte lengths of staged Key-value store values or work-item
/// payloads without allocating a temporary `String`.
struct ByteCounter(u64);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_encoded_bytes(value: &serde_json::Value) -> u64 {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Accepted row bytes contributed by an attempt's staged Key-value store
/// writes (inline rows only; large external files write only metadata).
fn staged_write_bytes(writes: &[goodfetch_engine::staging::StagedWrite]) -> u64 {
    use goodfetch_engine::key_value_store::INLINE_MAX_BYTES;
    use goodfetch_engine::staging::StagedWrite;
    let mut total = 0_u64;
    for write in writes {
        let row = match write {
            StagedWrite::Set { key, value } => u64::try_from(key.len())
                .unwrap_or(u64::MAX)
                .saturating_add(json_encoded_bytes(value)),
            StagedWrite::SetBytes {
                key,
                content_type,
                bytes,
            } => {
                let inline = if bytes.len() <= INLINE_MAX_BYTES {
                    bytes.len()
                } else {
                    0
                };
                u64::try_from(key.len() + content_type.len() + inline).unwrap_or(u64::MAX)
            }
            StagedWrite::Delete { .. } => 0,
        };
        total = total.saturating_add(row);
    }
    total
}

/// Accepted row bytes contributed by newly admitted work items written into
/// `work_items`.
pub(crate) fn leasable_bytes(items: &[work_items::Leased]) -> u64 {
    let mut total = 0_u64;
    for item in items {
        let req = &item.crawl_request;
        let base = req.url.len()
            + req.label.len()
            + req.body.as_ref().map_or(0, |body| body.bytes().len());
        let payload = req.payload.as_ref().map_or(0, json_encoded_bytes);
        total = total
            .saturating_add(u64::try_from(base).unwrap_or(u64::MAX))
            .saturating_add(payload);
    }
    total
}

/// Why an attempt's commit did not count.
#[derive(Debug)]
pub(crate) enum CommitError {
    /// The lease ended first, or the run file holds a later one of its
    /// work item: `lease_lost`.
    LeaseLost,
    /// The run file refused or failed the write.
    RunState(RunStateError),
}

impl WorkItemLease {
    /// Renews it for `length` from now; one that ended stays ended.
    pub(crate) fn renew(&self, length: Duration) {
        self.renew_counting(length, |_| false);
    }

    /// Renews it for `length` from now, unless it ended, in the same step
    /// as `count` changes its count of permit waits under way, so its
    /// handler's end never reads one without the other; `count` says
    /// whether it changed the count.
    fn renew_counting(&self, length: Duration, count: impl FnOnce(&mut u32) -> bool) {
        let now = self.0.leases.clock.now();
        let mut renewed = None;
        self.0.state.send_if_modified(|held| {
            let counted = count(&mut held.permit_waits);
            if held.released || !held.lease.holds_at(now) {
                return counted;
            }
            let lease = held.lease.renewed(now, length);
            let lengthened = lease != held.lease;
            if lengthened {
                renewed = Some(lease);
                held.lease = lease;
            }
            counted || lengthened
        });
        if let Some(lease) = renewed {
            self.trace("renew", &lease, None);
        }
    }

    /// How long it was granted for.
    pub(crate) fn length(&self) -> Duration {
        self.0.length
    }

    /// Begins a wait excluded from the handler's timeout (ADR 0092 Human
    /// pause or ADR 0093 navigation-gate permit): synchronously renews the
    /// lease and pauses the enclosing handler clock until
    /// [`Self::end_excluded_wait`] is called.
    pub(crate) fn begin_excluded_wait(&self) {
        self.renew_counting(self.0.length, |waits| {
            *waits += 1;
            true
        });
    }

    /// Ends a wait started by [`Self::begin_excluded_wait`]: synchronously
    /// renews the lease once more and resumes the enclosing handler clock.
    pub(crate) fn end_excluded_wait(&self) {
        self.renew_counting(self.0.length, |waits| {
            *waits = waits
                .checked_sub(1)
                .expect("invariant: an excluded wait ends after it began");
            true
        });
    }

    /// Periodically renews the lease (`RENEWALS_PER_LENGTH` times per length)
    /// until `stopped` resolves or the lease ends (released or expired).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops renewing the lease.
    pub(crate) async fn renew_until(&self, stopped: impl Future) {
        let length = self.0.length;
        let interval = (length / RENEWALS_PER_LENGTH).max(Duration::from_millis(1));
        tokio::pin!(stopped);
        let ended = self.ended();
        tokio::pin!(ended);
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => break,
                _ = &mut ended => break,
                () = self.0.leases.clock.sleep(interval) => self.renew(length),
            }
        }
    }

    /// Holds it through a wait of its handler's for a navigation gate's
    /// permit, until `wait_ended` (ADR 0093): renews it now and
    /// `RENEWALS_PER_LENGTH` times per length, and its handler's time does
    /// not run meanwhile; at the wait's end, renews it once more, and the
    /// handler's time runs again from there.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops renewing it and leaves the wait counted,
    /// until the lease runs out.
    pub(crate) async fn held_through_permit_wait(&self, wait_ended: impl Future) {
        self.begin_excluded_wait();
        self.renew_until(wait_ended).await;
        self.end_excluded_wait();
    }

    /// Keeps the lease renewed while `work` runs before the handler is sent
    /// (for example launching a browser Session or serving the attempt's
    /// document, each bounded by its own engine timeout such as
    /// `timeout.launch` or `timeout.navigation` rather than
    /// `timeout.handler`), while still ending immediately if the lease is
    /// explicitly released (run stop/abort/drain).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops renewing the lease and drops `work`.
    pub(crate) async fn held_while<F, T>(&self, work: F) -> Result<T, LeaseEnded>
    where
        F: Future<Output = T>,
    {
        self.check()?;
        let length = self.0.length;
        self.renew(length);
        tokio::pin!(work);
        let ended = self.ended();
        tokio::pin!(ended);
        let interval = (length / RENEWALS_PER_LENGTH).max(Duration::from_millis(1));
        loop {
            tokio::select! {
                biased;
                output = &mut work => {
                    self.renew(length);
                    return Ok(output);
                }
                ended = &mut ended => return Err(ended),
                () = self.0.leases.clock.sleep(interval) => self.renew(length),
            }
        }
    }

    /// Keeps the handler call `id`, sent under it, as the call enclosing
    /// the calls its handler makes from now on (ADR 0080). Renews the lease
    /// first so time spent on engine work before the handler call (fetching
    /// its document, hooks, page checks) does not count against the
    /// handler's `timeout.handler`; an already-ended lease stays ended. Its
    /// end is the lease's end less the lease's margin over the Run's
    /// `timeout.handler`, so a renewal moves it as it moves the lease.
    /// While a navigation-gate permit's wait is under way (ADR 0093) its
    /// time does not run: its end stays the timeout ahead, and the wait's
    /// last renewal, at its end, starts the handler's time again from
    /// there.
    pub(crate) fn handler_sent(&self, id: RequestId) {
        self.renew(self.0.length);
        let timeout = &self.0.leases.handler_timeout;
        let call = EnclosingCall {
            operation: CRAWL_REQUEST_HANDLE.name.to_owned(),
            call_id: id,
        };
        let (clock, duration) = (self.0.leases.clock, timeout.duration());
        let margin = self.0.length.saturating_sub(duration);
        // The end reads the lease's state rather than the lease, which
        // holds it: the lease would never drop.
        let held = self.0.state.subscribe();
        self.0
            .handler
            .send_replace(Some(Enclosing::new(timeout, call, move || {
                let held = *held.borrow();
                let (now, expires_at) = (clock.now(), held.lease.expires_at());
                if held.permit_waits > 0 && held.lease.holds_at(now) {
                    return now.checked_add(duration).unwrap_or(expires_at);
                }
                expires_at.checked_sub(margin).unwrap_or(expires_at)
            })));
    }

    /// The end of the handler call last sent under it ([`Self::handler_sent`]);
    /// none until one is sent, and a code-free crawl sends none.
    pub(crate) fn enclosing(&self) -> Option<Enclosing> {
        self.0.handler.borrow().clone()
    }

    /// Registers the active page this attempt's handler is running on, for
    /// `crawl_request.kept_response` and `crawl_request.kept_responses`
    /// (ADR 0110).
    pub(crate) fn set_active_page(
        &self,
        page_id: goodfetch_protocol::page::PageId,
        tier: goodfetch_protocol::foxhound::fetch::FetchTier,
        label: String,
        keeps_responses: bool,
    ) {
        let epoch = self.0.state.borrow().lease.epoch();
        self.0.leases.staging.set_active_page(
            &self.0.request.id,
            epoch,
            page_id,
            tier,
            label,
            keeps_responses,
        );
    }

    /// Clears the active handler page for this attempt and signals waiters.
    pub(crate) fn clear_active_page(&self) {
        let epoch = self.0.state.borrow().lease.epoch();
        self.0
            .leases
            .staging
            .clear_active_page(&self.0.request.id, epoch);
    }

    /// Gives it back as its attempt ends; it then lets nothing more leave.
    pub(crate) fn release(&self) {
        self.release_with_reason("released");
    }

    /// Gives it back with the recorded `reason` surfaced in `attempt_ended`'s
    /// details (`{ reason }`, ADR 0093).
    pub(crate) fn release_with_reason(&self, reason: &'static str) {
        let now = self.0.leases.clock.now();
        let mut released = None;
        self.0.state.send_if_modified(|held| {
            if held.released || !held.lease.holds_at(now) {
                return false;
            }
            held.released = true;
            released = Some(held.lease);
            true
        });
        self.discard_with_reason(reason);
        if let Some(lease) = released {
            self.trace("release", &lease, None);
        }
    }

    /// Discards what its attempt staged so far and stages anew, as its
    /// handler runs again on another tier with its first answer discarded:
    /// an escalation or a sample's browser run (ADR 0093). Answers what
    /// the discarded run had staged, which a sample compares.
    /// Its robots.txt mark, which holds for its request's URL whatever
    /// the tier, is kept.
    pub(crate) fn restage(&self) -> SoFar {
        let epoch = self.0.state.borrow().lease.epoch();
        let staging = &self.0.leases.staging;
        let work_item = self.0.request.id.as_str();
        let robots_txt = staging.robots_txt(work_item, epoch);
        let pushed = staging.discard(work_item, epoch);
        if self.check().is_ok() {
            staging.open_with_url(Arc::clone(&self.0.request), self.0.url.clone(), epoch);
            if robots_txt.is_some() {
                staging.fetched(
                    AttemptKey::new(work_item, epoch),
                    Fetched {
                        robots_txt,
                        ..Fetched::default()
                    },
                );
            }
        }
        pushed
    }

    /// The crawl's declared Datasets and compiled schema validators, built
    /// once as the crawl opened (ADR 0140, F4).
    pub(crate) fn datasets(&self) -> &Datasets {
        &self.0.leases.datasets
    }

    /// Sets aside what its attempt staged so far, its run that commits,
    /// while a run whose staging is discarded runs after it (a sample's
    /// `discovered_api` run, or the Record stage's Hooks); `None` once the
    /// attempt ended.
    pub(crate) fn set_aside(&self) -> Option<SetAside> {
        self.0.leases.staging.set_aside(self.attempt())
    }

    /// Puts back what [`WorkItemLease::set_aside`] set aside, what was
    /// staged since discarded.
    pub(crate) fn put_back(&self, set_aside: SetAside) {
        self.0.leases.staging.put_back(self.attempt(), set_aside);
    }

    /// How many Records its attempt pushed into staging so far.
    pub(crate) fn staged_record_count(&self) -> usize {
        self.0.leases.staging.record_count(self.attempt())
    }

    /// Notes that its request's URL is one its origin's robots.txt
    /// disallows, fetched while `site_preferences.respect_robots_txt` was
    /// off, which the Provenance of each Record it commits marks (ADR
    /// 0086).
    pub(crate) fn robots_txt_ignored(&self) {
        self.0.leases.staging.fetched(
            self.attempt(),
            Fetched {
                robots_txt: Some(RobotsTxtMark::Ignored),
                ..Fetched::default()
            },
        );
    }

    /// Notes how its attempt's run fetched its document, which the
    /// Provenance of each Record it commits names.
    pub(crate) fn fetched(&self, fetched: Fetched) {
        self.0.leases.staging.fetched(self.attempt(), fetched);
    }

    /// Notes the final post-redirect/post-navigation URL of this attempt when
    /// useful-document yield tracking is enabled (zero allocations and zero
    /// staging locks when disabled; STYLE.md / ADR 0138).
    pub(crate) fn set_final_url(&self, url: &str) {
        if self.0.leases.yield_policy.is_none() {
            return;
        }
        self.0
            .leases
            .staging
            .set_final_url(self.attempt(), url.to_owned());
    }

    /// Its attempt: its work item under the lease epoch it holds now.
    fn attempt(&self) -> AttemptKey<&str> {
        AttemptKey::new(
            self.0.request.id.as_str(),
            self.0.state.borrow().lease.epoch(),
        )
    }

    /// Whether its work item declared an Effect, in this attempt or an
    /// earlier one (ADR 0106).
    pub(crate) fn declares_effect(&self) -> bool {
        self.0.leases.staging.declares_effect(&self.0.request.id)
    }

    /// Discards what its attempt staged and did not commit.
    fn discard_with_reason(&self, reason: &'static str) {
        let epoch = self.0.state.borrow().lease.epoch();
        self.0
            .leases
            .staging
            .discard_with_reason(&self.0.request.id, epoch, reason);
    }

    /// Waits until it ends: until its attempt releases it, or until the
    /// monotonic clock passes its end, renewals included.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub(crate) async fn ended(&self) -> LeaseEnded {
        let mut changes = self.0.state.subscribe();
        loop {
            if let Err(ended) = self.check() {
                return ended;
            }
            let expires_at = changes.borrow_and_update().lease.expires_at();
            tokio::select! {
                () = self.0.leases.clock.sleep_until(expires_at) => {}
                _ = changes.changed() => {}
            }
        }
    }

    /// Commits what its attempt staged, once, with its work item's outcome
    /// ended at `ended_at`, when it still holds and the run file holds it
    /// too, each Record naming its Provenance and keeping every value `masks`
    /// holds as its `%name%`; answers what it committed: the kept files of
    /// the Run's folder the staged Key-value store writes took out, which
    /// the caller forgets, the requests it added through a link suspected a
    /// trap and kept marked, whose Provenance the caller writes (ADR 0035),
    /// and the work items it added keyed. A job of its own: an attempt's
    /// outcome writes [`WorkItemLease::committing`]'s [`Commit`] in its one
    /// job instead (ADR 0138), which answers the crawl's Run state what it
    /// changed of its requests by state. This one answers it to nobody: a
    /// running crawl calls it only for a late answer, whose lease ended
    /// first, so it is refused before any write.
    ///
    /// # Errors
    ///
    /// `LeaseLost` when it ended first or the run file holds a later lease
    /// of its work item, and nothing is committed; `RunState` when the write
    /// failed or a later writer holds the run file.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued may still commit it.
    pub(crate) async fn commit(
        &self,
        state: &RunState,
        masks: &Masks,
        ended_at: SystemTime,
    ) -> Result<Committed, CommitError> {
        let commit = self.committing(state, masks, ended_at)?;
        let written = state
            .write(move |connection| commit.write(connection, &mut Changed::default()))
            .await;
        self.committed(written)
    }

    /// What committing this attempt writes, as [`WorkItemLease::commit`]
    /// says, for a write of `state` to run with [`Commit::write`], whose
    /// answer [`WorkItemLease::committed`] then reads.
    ///
    /// # Errors
    ///
    /// `LeaseLost` when it ended first: nothing is to be committed.
    pub(crate) fn committing(
        &self,
        state: &RunState,
        masks: &Masks,
        ended_at: SystemTime,
    ) -> Result<Commit, CommitError> {
        let lease = self.0.state.borrow().lease;
        if self.check().is_err() {
            self.trace("refuse_commit", &lease, Some("lease_lost"));
            return Err(CommitError::LeaseLost);
        }
        let leases = &self.0.leases;
        Ok(Commit {
            work_item: self.0.request.id.clone(),
            epoch: lease.epoch(),
            staging: leases.staging.clone(),
            counted_work: leases.work.clone(),
            declared: leases.datasets.clone(),
            keys: leases.keys.clone(),
            masks: masks.clone(),
            clean_up_rules: leases.clean_up_rules.clone(),
            yield_policy: leases.yield_policy.clone(),
            folder: state
                .path()
                .parent()
                .expect("invariant: a run file lies in its Run's folder")
                .to_owned(),
            ended_at,
        })
    }

    /// What the write of a [`Commit`] of it answered, `written`, as
    /// [`WorkItemLease::commit`] answers it, each transition traced.
    ///
    /// # Errors
    ///
    /// As [`WorkItemLease::commit`]'s.
    pub(crate) fn committed(
        &self,
        written: Result<Option<Committed>, RunStateError>,
    ) -> Result<Committed, CommitError> {
        let lease = self.0.state.borrow().lease;
        match written {
            Ok(Some(committed)) => {
                self.trace("commit", &lease, None);
                Ok(committed)
            }
            Ok(None) => {
                self.trace("refuse_commit", &lease, Some("lease_lost"));
                Err(CommitError::LeaseLost)
            }
            Err(error) => {
                if let RunStateError::Fenced { .. } = error {
                    self.trace("refuse_commit", &lease, Some("run_epoch"));
                }
                Err(CommitError::RunState(error))
            }
        }
    }

    /// Traces one transition of the run fencing model.
    fn trace(&self, transition: &'static str, lease: &Lease, reason: Option<&'static str>) {
        let leases = &self.0.leases;
        let since = |moment: Instant| {
            u64::try_from(moment.saturating_duration_since(leases.origin).as_millis())
                .unwrap_or(u64::MAX)
        };
        tracing::trace!(
            target: TARGET,
            transition,
            run_id = &*leases.run_id,
            run_epoch = leases.run_epoch,
            work_item = self.0.request.id.as_str(),
            lease_epoch = lease.epoch(),
            now = since(leases.clock.now()),
            expires_at = since(lease.expires_at()),
            reason,
            "a work item's lease changed"
        );
    }
}

impl LeaseCheck for WorkItemLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        let held = *self.0.state.borrow();
        if held.released {
            return Err(LeaseEnded::Released);
        }
        if held.lease.holds_at(self.0.leases.clock.now()) {
            return Ok(());
        }
        let first = self
            .0
            .state
            .send_if_modified(|held| !std::mem::replace(&mut held.expired, true));
        if first {
            self.discard_with_reason("lease_lost");
            self.trace("expire", &held.lease, None);
        }
        Err(LeaseEnded::Lost)
    }

    /// `attempt_ended`: the handler's page sent nothing more once its
    /// attempt's lease ended (ADRs 0003 and 0087).
    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
        let epoch = self.0.state.borrow().lease.epoch();
        let reason = match ended {
            LeaseEnded::Lost => "lease_lost",
            LeaseEnded::Released => self
                .0
                .leases
                .staging
                .ended_reason(&self.0.request.id, epoch),
        };
        CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "the page's attempt ended with its lease ({ended}), so it sent nothing more (`{method}` withheld)"
            ),
            &serde_json::json!({
                "crawl_request_id": &self.0.request.id,
                "reason": reason,
            }),
        )
    }

    /// Its attempt: its work item, the crawl request, under its epoch.
    fn effect_attempt(&self) -> Option<EffectAttempt> {
        Some(EffectAttempt {
            crawl_request_id: self.0.request.id.clone(),
            lease_epoch: self.0.state.borrow().lease.epoch(),
        })
    }
}

#[cfg(test)]
mod tests;
