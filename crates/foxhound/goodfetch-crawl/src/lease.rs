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
use goodfetch_dataset::{Checked, Datasets};
use goodfetch_engine::CallError;
use goodfetch_engine::admission::Keys;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::{Deadline, Enclosing};
use goodfetch_engine::lease::{AttachLeaseSignal, LeaseCheck, LeaseEnded};
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::{RunState, RunStateError};
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::connection::EnclosingCall;
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_REQUEST_HANDLE, CrawlRequest, PushedRecord, TIMEOUT_HANDLER,
};
use goodfetch_protocol::foxhound::provenance::RobotsTxtMark;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::lend::AttachEndReason;
use goodfetch_protocol::run::CrawlRequestRef;
use tokio::sync::watch;
use tokio::time::Instant;

pub(crate) use crate::staging::SoFar;
use crate::staging::{SetAside, Staging};
use crate::work_items::{self, AttemptKey, Changed, CleanUpRules, Fetched, FieldsRead};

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
        }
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

    /// The same, each commit checking its Records against `datasets`, the
    /// crawl's, built once as it opened (ADR 0138).
    #[must_use]
    pub(crate) fn checking_against(mut self, datasets: Datasets) -> Self {
        self.datasets = datasets;
        self
    }

    /// Grants the lease of epoch `lease_epoch` on `request`, which the
    /// run file already holds, for `length` from now.
    pub(crate) fn grant(
        &self,
        request: CrawlRequestRef,
        lease_epoch: u64,
        length: Duration,
    ) -> WorkItemLease {
        let lease = Lease::granted(lease_epoch, self.clock.now(), length);
        let request = Arc::new(request);
        self.staging.open(Arc::clone(&request), lease_epoch);
        let (state, _) = watch::channel(Held {
            lease,
            released: false,
            expired: false,
            permit_waits: 0,
        });
        let granted = WorkItemLease(Arc::new(Shared {
            leases: self.clone(),
            request,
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
    /// How many of its handler's waits for a navigation-gate permit are
    /// under way, which its handler's time does not count (ADR 0093).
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
    folder: std::path::PathBuf,
    /// Its answer's Records, checked against their Datasets on the page's
    /// task rather than on the writer's thread, or the first refusal.
    records: Result<Checked, CallError>,
    ended_at: SystemTime,
}

impl Commit {
    /// Its attempt.
    pub(crate) fn attempt(&self) -> AttemptKey<&str> {
        AttemptKey::new(&self.work_item, self.epoch)
    }

    /// When its work item's outcome ends.
    pub(crate) fn ended_at(&self) -> &SystemTime {
        &self.ended_at
    }

    /// Whether record validation already refused this commit.
    pub(crate) fn is_refused(&self) -> bool {
        self.records.is_err()
    }

    /// Writes it in `connection`'s transaction: `None` when the run file no
    /// longer holds its lease, the refusal of a Record that does not hold
    /// for its Dataset, nothing written then, or what it committed, which
    /// `changed` counts among the crawl's requests by state.
    ///
    /// # Errors
    ///
    /// The run state's.
    pub(crate) fn write(
        self,
        connection: &rusqlite::Connection,
        changed: &mut Changed,
    ) -> rusqlite::Result<Option<Result<Committed, CallError>>> {
        let Self {
            work_item,
            epoch,
            staging,
            counted_work,
            declared,
            keys,
            masks,
            clean_up_rules,
            folder,
            records,
            ended_at,
        } = self;
        let mut staged = staging.take(&work_item, epoch);
        if work_items::attempt(connection, AttemptKey::new(&work_item, epoch))?.is_none() {
            return Ok(None);
        }
        let answered = match records {
            Ok(answered) => answered,
            Err(refused) => return Ok(Some(Err(refused))),
        };
        let replayed = staged.admit(connection, keys)?;
        let (writes, not_added, keyed) = (replayed.writes, replayed.not_added, replayed.keyed);
        changed.and(replayed.changed);
        let files = goodfetch_engine::key_value_store::apply(connection, &folder, writes)?;
        let suspected = staged.suspected(connection)?;
        let fetched = staged.fetched().clone();
        let fields = staged.fields().clone();
        let mut records = staged.records();
        records.append(answered);
        let committed = work_items::Committed {
            records: &records,
            fetched: &fetched,
            fields: &fields,
            masks: &masks,
            ended_at,
            not_added: &not_added,
            work: &counted_work,
            keeps_records: declared.keeps_records(),
            indexes_records: declared.indexes_records(),
            clean_up_rules: &clean_up_rules,
        };
        if !work_items::commit(connection, &work_item, epoch, committed, changed)? {
            return Ok(None);
        }
        let keyed = work_items::leasable_added(connection, &keyed)?;
        Ok(Some(Ok(Committed {
            files,
            suspected,
            keyed,
        })))
    }
}

/// Why an attempt's commit did not count.
#[derive(Debug)]
pub(crate) enum CommitError {
    /// The lease ended first, or the run file holds a later one of its
    /// work item: `lease_lost`.
    LeaseLost,
    /// A Record of the attempt's answer does not hold for its Dataset
    /// (`dataset_unknown`, `record_invalid`): nothing is committed, and the
    /// attempt fails with that error.
    Refused(CallError),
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
        let length = self.0.length;
        self.renew_counting(length, |waits| {
            *waits += 1;
            true
        });
        tokio::pin!(wait_ended);
        loop {
            tokio::select! {
                _ = &mut wait_ended => break,
                () = self.0.leases.clock.sleep(length / RENEWALS_PER_LENGTH) => self.renew(length),
            }
        }
        self.renew_counting(length, |waits| {
            *waits = waits
                .checked_sub(1)
                .expect("invariant: a permit wait ends after it began");
            true
        });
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
        self.discard();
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
            staging.open(Arc::clone(&self.0.request), epoch);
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

    /// Notes what its attempt read of its page's fields, which the
    /// Provenance of the Record it commits names (ADR 0123).
    pub(crate) fn fields_read(&self, fields: FieldsRead) {
        self.0.leases.staging.fields_read(self.attempt(), fields);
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
    fn discard(&self) {
        let epoch = self.0.state.borrow().lease.epoch();
        self.0.leases.staging.discard(&self.0.request.id, epoch);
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

    /// Commits `records`, its attempt's answer, once, after the Records the
    /// attempt pushed and with what else it staged and its work item's
    /// outcome ended at `ended_at`, when it still holds, the run file
    /// holds it too and each of `records` holds for the Dataset it names,
    /// each Record naming its Provenance and keeping every value `masks`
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
    /// of its work item, and nothing is committed; `Refused` when a Record
    /// of `records` does not hold, and nothing is committed; `RunState`
    /// when the write failed or a later writer holds the run file.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued may still commit it.
    pub(crate) async fn commit(
        &self,
        state: &RunState,
        masks: &Masks,
        records: Vec<PushedRecord>,
        ended_at: SystemTime,
    ) -> Result<Committed, CommitError> {
        let commit = self.committing(state, masks, records, ended_at)?;
        let written = state
            .write(move |connection| commit.write(connection, &mut Changed::default()))
            .await;
        self.committed(written)
    }

    /// What committing `records` writes, as [`WorkItemLease::commit`]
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
        records: Vec<PushedRecord>,
        ended_at: SystemTime,
    ) -> Result<Commit, CommitError> {
        let lease = self.0.state.borrow().lease;
        if self.check().is_err() {
            self.trace("refuse_commit", &lease, Some("lease_lost"));
            return Err(CommitError::LeaseLost);
        }
        let leases = &self.0.leases;
        // A Record is checked here, on the page's task: no Record is
        // validated on the run file's writer thread.
        let records = leases.datasets.check(records, &leases.work);
        Ok(Commit {
            work_item: self.0.request.id.clone(),
            epoch: lease.epoch(),
            staging: leases.staging.clone(),
            counted_work: leases.work.clone(),
            declared: leases.datasets.clone(),
            keys: leases.keys.clone(),
            masks: masks.clone(),
            clean_up_rules: leases.clean_up_rules.clone(),
            folder: state
                .path()
                .parent()
                .expect("invariant: a run file lies in its Run's folder")
                .to_owned(),
            records,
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
        written: Result<Option<Result<Committed, CallError>>, RunStateError>,
    ) -> Result<Committed, CommitError> {
        let lease = self.0.state.borrow().lease;
        match written {
            Ok(Some(Ok(committed))) => {
                self.trace("commit", &lease, None);
                Ok(committed)
            }
            Ok(Some(Err(refused))) => Err(CommitError::Refused(refused)),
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

    /// Remaining lease duration on the monotonic clock, or why the lease ended.
    pub(crate) fn remaining(&self) -> Result<Duration, LeaseEnded> {
        self.check()?;
        let expires_at = self.0.state.borrow().lease.expires_at();
        let now = self.0.leases.clock.now();
        Ok(expires_at.saturating_duration_since(now))
    }

    /// Waits until this work item's lease ends (`LeaseEnded::Lost` on expiry
    /// or `LeaseEnded::Released` on attempt release), respecting renewals.
    pub(crate) async fn wait_ended(&self) -> LeaseEnded {
        let mut rx = self.0.state.subscribe();
        let clock = self.0.leases.clock;
        loop {
            if let Err(ended) = self.check() {
                return ended;
            }
            let expires_at = rx.borrow_and_update().lease.expires_at();
            tokio::select! {
                biased;
                changed = rx.changed() => {
                    if changed.is_err() {
                        return LeaseEnded::Released;
                    }
                }
                () = clock.sleep_until(expires_at) => {
                    if let Err(ended) = self.check() {
                        return ended;
                    }
                }
            }
        }
    }

    /// Subscribes a raw CDP attach server (local relay or Browser host) to this
    /// work item's lease: immediately delivers the remaining lease duration on
    /// grant, re-emits the updated remaining duration on every renewal, and
    /// emits `Ended(LeaseLost | LeaseReleased)` as soon as the lease ends
    /// (ADR 0003).
    pub(crate) fn subscribe_attach(
        &self,
        owner: &TaskStarter,
    ) -> Result<watch::Receiver<AttachLeaseSignal>, LeaseEnded> {
        let initial = self.remaining()?;
        let (tx, rx) = watch::channel(AttachLeaseSignal::Active { remaining: initial });
        let lease = self.clone();
        owner.spawn(async move {
            let mut state_rx = lease.0.state.subscribe();
            let clock = lease.0.leases.clock;
            let mut last_expires = state_rx.borrow_and_update().lease.expires_at();
            loop {
                if let Err(ended) = lease.check() {
                    let _ = tx.send(AttachLeaseSignal::Ended(ended.as_attach_reason()));
                    return;
                }
                tokio::select! {
                    biased;
                    () = tx.closed() => return,
                    changed = state_rx.changed() => {
                        if changed.is_err() {
                            let _ = tx.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseReleased));
                            return;
                        }
                        let held = *state_rx.borrow_and_update();
                        if held.released {
                            let _ = tx.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseReleased));
                            return;
                        }
                        let next_expires = held.lease.expires_at();
                        if next_expires > last_expires {
                            last_expires = next_expires;
                            let remaining = next_expires.saturating_duration_since(clock.now());
                            let _ = tx.send(AttachLeaseSignal::Active { remaining });
                        }
                    }
                    () = clock.sleep_until(last_expires) => {
                        if let Err(ended) = lease.check() {
                            let _ = tx.send(AttachLeaseSignal::Ended(ended.as_attach_reason()));
                            return;
                        }
                    }
                }
            }
        });
        Ok(rx)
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
            self.discard();
            self.trace("expire", &held.lease, None);
        }
        Err(LeaseEnded::Lost)
    }

    /// `attempt_ended`: the handler's page sent nothing more once its
    /// attempt's lease ended (ADRs 0003 and 0087).
    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
        CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "the page's attempt ended with its lease ({ended}), so it sent nothing more (`{method}` withheld)"
            ),
            &serde_json::json!({}),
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
