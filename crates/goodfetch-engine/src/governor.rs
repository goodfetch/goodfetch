//! The Resource governor (ADR 0040): one per engine process, under its
//! ownership tree, which admits three kinds of work separately, HTTP and
//! discovered-API fetches, open browser pages and model calls, each between
//! its floor and its ceiling, and shares each fairly between the live Runs.
//! At every `governor.sample_interval`, read on the `Clock`, it reads the
//! machine (the `system` module), its settings from the engine's snapshot
//! of the machine's settings, which the engine's own writes and each Run's
//! admission refresh between samples (ADR 0140), the engine's CPU time
//! against its allowance, the CPUs it may use as `available_parallelism`
//! counts them, and the Tokio workers' busy time
//! (`worker_total_busy_duration`); its controller sizes each kind's target
//! from them, the `shares` module admits up to it, and what it read and
//! decided is its [`SystemInfo`], which the engine sends as
//! `engine.system_info` and records as metrics.
//!
//! At each sample it also reads, once per filesystem, every filesystem
//! holding a folder it is asked to sample (ADR 0122): the run folders, the
//! Goodfetch home and the engine's temporary folder, and any folder a Run
//! writes to that its holder adds. Each is at a storage level, `normal`,
//! `low` or `critical`, set by `storage.low_free` and
//! `storage.critical_free`, read from that snapshot at each sample;
//! a level change is logged at warning, or at info on the way back. What
//! it found is its [`StorageSample`], which the Runs act on.
//!
//! An engine samples only when its starter gives it the machine to read, as
//! each Product's executable does; otherwise its governor holds each kind
//! at its default ceiling, ADR 0004's fixed cap, and reads no filesystem.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::governor::{
    CRITICAL, Concurrency, CpuReading, GovernorLevel, HOST_MEMORY, KindConcurrency,
    LAST_RESORT_AFTER, MEMORY_ALLOWANCE, MemoryReading, PRESSURE, SAMPLE_INTERVAL, SystemInfo,
    WaitingForAdmission, WorkKind,
};
use goodfetch_protocol::storage::StorageLevel;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::clock::Clock;
use crate::settings::{Layers, MachineSettings, Resolved, Settings, catalog_default, resolve};
use crate::tasks::TaskOwner;

mod browsers;
mod controller;
mod ladder;
mod plugins;
pub mod published;
mod shares;
mod storage;
mod system;

pub use browsers::{BrowserFootprint, BrowserUse, GovernedBrowser, PageHold};
pub use ladder::{Weight, last_resort_run};
pub use plugins::GovernedPlugin;
pub use published::{PublishedCeilingsError, PublishedGovernorCeilings, PublishedWorkKindCeilings};
pub use shares::{OwedBrowserPages, Permit, RunShare};
pub use storage::{
    Filesystem, FilesystemInodes, FilesystemReading, FilesystemSource, Held, StorageSample,
};
pub use system::System;

use plugins::Plugins;
use storage::{Folders, Settled};

use controller::{Bounds, Controller, Decision, Limits, Reading};
use shares::Shares;
use system::{Cgroup, Inputs, SystemReading};

/// The engine's Resource governor: a handle any task may clone.
#[derive(Clone, Debug)]
pub struct Governor {
    shares: Shares,
    plugins: Plugins,
    info: watch::Receiver<Option<SystemInfo>>,
    /// Where it reads filesystems; none when it never samples.
    system: Option<System>,
    folders: Folders,
    storage: watch::Receiver<Arc<StorageSample>>,
    /// How many storage samples it has begun.
    begun: watch::Receiver<u64>,
    settled: watch::Receiver<Settled>,
    last_resort: watch::Receiver<LastResort>,
}

/// A live Run's part of the Resource governor (ADRs 0040 and 0145): its
/// share of the governor's admissions, with the governor's last sample,
/// and its folder's filesystem, sampled while it lives (ADR 0122). Each
/// clone is the same part: the share and the sample are given back once
/// the last drops.
#[derive(Clone, Debug)]
pub struct RunGovernor {
    share: Arc<RunShare>,
    _sampled: Arc<Held>,
    system_info: watch::Receiver<Option<SystemInfo>>,
}

impl RunGovernor {
    /// Its share, through which the Run takes each HTTP fetch, browser
    /// page and model call it runs, in turn with the other live Runs, up
    /// to its `governor.run_share`.
    pub fn share(&self) -> &RunShare {
        &self.share
    }

    /// What the governor read and decided at its last sample, once it
    /// sampled: what a Run's progress says of its concurrency.
    pub fn system_info(&self) -> Option<SystemInfo> {
        self.system_info.borrow().clone()
    }

    /// Waits until the governor has recorded its first sample, returning at
    /// once if a sample is already available.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: callers can await it again.
    pub async fn wait_for_first_sample(&self) {
        if self.system_info.borrow().is_some() {
            return;
        }
        let mut rx = self.system_info.clone();
        let _ = rx.wait_for(Option::is_some).await;
    }

    /// Snapshot describing a call waiting on the Resource governor for `kind`
    /// (ADR 0040, FQ107), combining live `(in_use, target)` with the latest
    /// pressure sample when available.
    #[must_use]
    pub fn waiting_info(&self, kind: WorkKind) -> WaitingForAdmission {
        let (in_use, target) = self.share.usage(kind);
        let sample = self.system_info.borrow();
        WaitingForAdmission {
            work_kind: kind,
            level: sample.as_ref().map(|info| info.level),
            pressure_source: sample.as_ref().and_then(|info| info.pressure_source),
            in_use,
            target,
        }
    }
}

/// Whether a sample found the governor at its last resort (ADR 0040).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LastResort {
    /// The sample's number, from 1 for the first.
    pub sample: u64,
    /// Whether memory stayed critical at the floor past
    /// `governor.last_resort_after`.
    pub reached: bool,
}

impl Governor {
    /// A governor that samples `system` every `governor.sample_interval`
    /// on `clock`, reading its settings at each sample from the snapshot
    /// `settings` keeps of the machine's settings, as a task of `owner`,
    /// until `owner` stops, counting a sample's work on `work` (ADR 0140's
    /// E4). It admits nothing before its first sample, taken at once:
    /// each target starts at the ceiling the machine's settings give,
    /// which only that sample reads, never at the built-in one (ADR 0040).
    /// A Run that asks first waits for its turn, which the first sample
    /// gives it.
    pub fn start(
        system: System,
        settings: Settings,
        clock: Clock,
        owner: &TaskOwner,
        work: CountedWork,
    ) -> Self {
        let blocking = owner.part("Resource governor");
        let state_owner = blocking.state_owner();
        let shares = Shares::owned([0; 3], state_owner.clone());
        let plugins = Plugins::owned(state_owner.clone());
        let (sender, info) = watch::channel(None);
        let (stored, storage) = watch::channel(Arc::new(StorageSample::default()));
        let (beginning, begun) = watch::channel(0);
        let (settling, settled) = watch::channel(Settled::built_in());
        let (resorting, last_resort) = watch::channel(LastResort::default());
        let folders = Folders::owned(state_owner);
        let sampled_system = system.clone();
        let sampler = Sampler {
            system: system.counting(work),
            defaults: defaults(&settings),
            settings,
            clock,
            shares: shares.clone(),
            plugins: plugins.clone(),
            sender,
            blocking,
            folders: folders.clone(),
            stored,
            beginning,
            settling,
            last_resort: resorting,
        };
        let token = owner.token().clone();
        owner.spawn(async move {
            tokio::select! {
                () = token.cancelled() => {}
                () = sampler.run() => {}
            }
        });
        Self {
            shares,
            plugins,
            info,
            system: Some(sampled_system),
            folders,
            storage,
            begun,
            settled,
            last_resort,
        }
    }

    /// A governor that never samples: each kind stays at its default
    /// ceiling.
    pub fn unsampled() -> Self {
        let ceilings = WorkKind::ALL
            .map(|kind| u32::try_from(catalog_default::<u64>(kind.ceiling())).unwrap_or(u32::MAX));
        Self {
            shares: Shares::new(ceilings),
            plugins: Plugins::default(),
            info: watch::channel(None).1,
            system: None,
            folders: Folders::default(),
            storage: watch::channel(Arc::new(StorageSample::default())).1,
            begun: watch::channel(0).1,
            settled: watch::channel(Settled::built_in()).1,
            last_resort: watch::channel(LastResort::default()).1,
        }
    }

    /// Subscribes to the monotonic counter incremented whenever any browser
    /// leaves `PageHold::Person` so deferred memory/storage stops act promptly
    /// once control is released (ADRs 0040, 0122), adding no work per governor
    /// sample.
    pub(crate) fn person_hold_released(&self) -> watch::Receiver<u64> {
        self.shares.subscribe_person_holds()
    }

    /// Registers a running process Plugin's OS process ID with the governor's
    /// sampler (ADRs 0033 and 0040, issue 867): at each `governor.sample_interval`
    /// the sampler measures its footprint once alongside the browsers and
    /// publishes it on the returned handle. Dropping the handle unregisters it.
    pub fn register_plugin(&self, process: u32) -> GovernedPlugin {
        self.plugins.register(process)
    }

    /// Samples the filesystem holding `folder` from the next sample on,
    /// until the answer drops (ADR 0122).
    pub fn sample(&self, folder: PathBuf) -> Held {
        self.folders.hold(folder)
    }

    /// Samples the filesystem holding each of `folders`, all from the same
    /// sample on, so that no sample finds some of them without the others,
    /// until each answer drops (ADR 0122).
    pub fn sample_together(&self, folders: impl IntoIterator<Item = PathBuf>) -> Vec<Held> {
        self.folders.hold_together(folders)
    }

    /// What it found of the filesystems at its last storage sample, which
    /// changes at each sample; empty before the first, or ever when it
    /// never samples.
    pub fn storage(&self) -> watch::Receiver<Arc<StorageSample>> {
        self.storage.clone()
    }

    /// How many storage samples it has begun: a sample numbered up to it
    /// read the filesystems no later than a read made after this answer
    /// (ADR 0122); none when it never samples.
    pub fn storage_samples_begun(&self) -> u64 {
        *self.begun.borrow()
    }

    /// The level now of the filesystem holding `path`, a folder or a file
    /// to write, under the settings of its last sample; none when it never
    /// samples or the filesystem cannot be read. Blocking: run it under a
    /// blocking policy.
    pub fn storage_at(&self, path: &Path) -> Option<Filesystem> {
        let settled = *self.settled.borrow();
        self.system.as_ref()?.disk_at(path, &settled)
    }

    /// A Run joins with `share`, its `governor.run_share` in percent of
    /// each kind's target.
    pub fn join(&self, share: u64) -> RunShare {
        self.shares.join(share)
    }

    /// A live Run's part of it, as the Run opens: it joins with `share`, as
    /// [`Governor::join`] does, and the filesystem holding its `folder` is
    /// sampled while the answer lives (ADR 0122).
    pub fn join_run(&self, share: u64, folder: PathBuf) -> RunGovernor {
        RunGovernor {
            share: Arc::new(self.join(share)),
            _sampled: Arc::new(self.sample(folder)),
            system_info: self.system_info(),
        }
    }

    /// What it read and decided at its last sample, which changes at each
    /// sample; none before the first, or ever when it never samples.
    pub fn system_info(&self) -> watch::Receiver<Option<SystemInfo>> {
        self.info.clone()
    }

    /// Whether each sample found it at its last resort, which changes at
    /// each sample; the Runs' registry stops one Run there, one at a time
    /// (ADR 0040).
    pub fn last_resort(&self) -> watch::Receiver<LastResort> {
        self.last_resort.clone()
    }

    /// Whether it is at its last resort: memory stayed critical at the
    /// floor past `governor.last_resort_after`.
    pub fn at_last_resort(&self) -> bool {
        self.info
            .borrow()
            .as_ref()
            .is_some_and(|info| info.last_resort)
    }
}

/// A Browser host's governor, as the engine sees it (ADRs 0022 and 0040):
/// the host runs a governor of its own where its browser runs and reports
/// what it decided, and the engine admits that Session's work by the
/// targets of its last report, not by its own. Until its first report,
/// each kind stays at one.
#[derive(Clone, Debug)]
pub struct HostGovernor {
    shares: Shares,
}

impl HostGovernor {
    /// A Browser host that has reported nothing yet.
    pub fn new() -> Self {
        Self {
            shares: Shares::new([1; 3]),
        }
    }

    /// The host reported `info`, what its governor read and decided.
    pub fn report(&self, info: &SystemInfo) {
        // Publish pressure before lowering targets so watchers waking on
        // `owes_more` observe Memory pressure instead of classifying eviction
        // as `lowered_count` (ADR 0143).
        self.shares.sampled(info.level, info.pressure_source);
        self.shares
            .set_targets(WorkKind::ALL.map(|kind| info.concurrency.of(kind).target));
    }

    /// A Session on the host joins with `share`, its Run's
    /// `governor.run_share`.
    pub fn join(&self, share: u64) -> RunShare {
        self.shares.join(share)
    }
}

impl Default for HostGovernor {
    fn default() -> Self {
        Self::new()
    }
}

impl Limits {
    fn of(settings: &Resolved) -> Self {
        let count =
            |setting: &Setting| u32::try_from(settings.get::<u64>(setting)).unwrap_or(u32::MAX);
        let bounds = WorkKind::ALL.map(|kind| Bounds {
            floor: count(kind.floor()),
            ceiling: count(kind.ceiling()),
        });
        Self {
            bounds,
            pressure: settings.get(&PRESSURE),
            critical: settings.get(&CRITICAL),
            last_resort_after: settings.get(&LAST_RESORT_AFTER),
        }
    }
}

/// The built-in values of `settings`' Product, without any layer.
fn defaults(settings: &Settings) -> Resolved {
    resolve(&Layers::default(), settings.product(), settings.product())
        .expect("invariant: the built-in defaults resolve")
}

/// The sampling loop's state.
struct Sampler {
    system: System,
    settings: Settings,
    /// The built-in values, which it samples on when the machine's settings
    /// cannot be read.
    defaults: Resolved,
    clock: Clock,
    shares: Shares,
    plugins: Plugins,
    sender: watch::Sender<Option<SystemInfo>>,
    /// Where the readings, which block, run.
    blocking: TaskOwner,
    /// The folders whose filesystems it samples.
    folders: Folders,
    /// Where each storage sample goes.
    stored: watch::Sender<Arc<StorageSample>>,
    /// Where it counts each storage sample as it begins, before it reads.
    beginning: watch::Sender<u64>,
    /// Where the storage settings of each sample go.
    settling: watch::Sender<Settled>,
    /// Where each sample says whether it is at its last resort.
    last_resort: watch::Sender<LastResort>,
}

/// What the previous sample read, which the next one's CPU and Tokio
/// shares are measured from.
struct Previous {
    at: Instant,
    cpu_time: Duration,
    /// Real wall-clock Tokio worker busy time at the previous sample; `None`
    /// when `Clock` is paused, because `worker_total_busy_duration` measures
    /// real wall time while `at` advances in virtual time.
    tokio_busy: Option<Duration>,
}

impl Previous {
    fn shares(
        &self,
        now: Instant,
        cpu_time: Duration,
        parallelism: usize,
        tokio_busy: Option<Duration>,
    ) -> (u64, u64) {
        let elapsed = now.duration_since(self.at);
        let cpu_busy = percent(cpu_time.saturating_sub(self.cpu_time), elapsed, parallelism);
        let tokio_share = match (tokio_busy, self.tokio_busy) {
            (Some(current), Some(before)) => {
                let workers = tokio::runtime::Handle::current()
                    .metrics()
                    .num_workers()
                    .max(1);
                percent(current.saturating_sub(before), elapsed, workers)
            }
            _ => 0,
        };
        (cpu_busy, tokio_share)
    }
}

impl Sampler {
    async fn run(self) {
        let started = self.clock.now();
        let system = self.system.clone();
        let cgroup = Arc::new(self.blocking.blocking(move || system.locate()).await);
        let mut controller = Controller::new();
        let mut previous: Option<Previous> = None;
        let mut levels: Vec<(Vec<PathBuf>, StorageLevel)> = Vec::new();
        let mut unread = None;
        loop {
            let machine = self.settings.snapshot().await;
            let settings = self.resolved(&machine, &mut unread);
            let limits = Limits::of(settings);
            let inputs = Inputs {
                memory_allowance: settings.get(&MEMORY_ALLOWANCE),
                pressure: limits.pressure,
                critical: limits.critical,
                host_memory: settings.get(&HOST_MEMORY),
            };
            let read;
            let browsers;
            (read, browsers, levels) = self.sample(settings, &cgroup, inputs, &levels).await;
            let now = self.clock.now();
            let tokio_busy = (!self.clock.is_paused()).then(tokio_busy);
            let parallelism = read.parallelism;
            let (cpu_busy, tokio_share) = previous.as_ref().map_or((0, 0), |previous| {
                previous.shares(now, read.cpu_time, parallelism, tokio_busy)
            });
            previous = Some(Previous {
                at: now,
                cpu_time: read.cpu_time,
                tokio_busy,
            });
            let decision = controller.step(
                &limits,
                &Reading {
                    at: now.duration_since(started),
                    allowance: read.allowance,
                    used: read.used,
                    host: read.host,
                    cpu_busy,
                    tokio_busy: tokio_share,
                    in_use: self.shares.in_use(),
                },
            );
            // Publish pressure before lowering targets so Spare watchers waking
            // on `owes_more` observe Memory pressure first (ADR 0143).
            self.shares.sampled(decision.level, decision.source);
            self.shares.set_targets(decision.admits);
            if decision.level == GovernorLevel::Critical {
                for process in self.shares.shed_browsers_at_critical() {
                    tracing::info!(process, "memory is critical: the governor sheds a browser");
                }
            }
            let cpu = CpuReading {
                parallelism: u32::try_from(parallelism).unwrap_or(u32::MAX),
                busy: u32::try_from(cpu_busy).unwrap_or(u32::MAX),
                tokio_busy: u32::try_from(tokio_share).unwrap_or(u32::MAX),
            };
            self.last_resort.send_modify(|last_resort| {
                last_resort.sample += 1;
                last_resort.reached = decision.last_resort;
            });
            self.sender.send_replace(Some(info(
                &limits,
                (&read, browsers),
                &decision,
                cpu,
                self.shares.in_use(),
            )));
            let interval = settings
                .get::<Duration>(&SAMPLE_INTERVAL)
                .max(Duration::from_millis(1));
            self.clock.sleep(interval).await;
        }
    }

    /// Reads the machine, its limits where `cgroup` says, and the
    /// filesystems of the folders held now under `settings`, in one
    /// blocking task; hands each browser its memory, sends the storage
    /// sample, and logs each change of level from `before`, the levels of
    /// the previous sample's filesystems by their folders; answers the
    /// machine's reading and this sample's levels.
    async fn sample(
        &self,
        settings: &Resolved,
        cgroup: &Arc<Cgroup>,
        inputs: Inputs,
        before: &[(Vec<PathBuf>, StorageLevel)],
    ) -> (SystemReading, u64, Vec<(Vec<PathBuf>, StorageLevel)>) {
        let settled = Settled::of(settings);
        let folders = self.folders.now();
        let system = self.system.clone();
        let cgroup = Arc::clone(cgroup);
        let (browser_sample, browser_processes) = self.shares.begin_browser_sample();
        let (browser_ids, mut processes): (Vec<u64>, Vec<u32>) =
            browser_processes.into_iter().unzip();
        let browser_count = browser_ids.len();
        let (plugin_ids, plugin_processes): (Vec<u64>, Vec<u32>) =
            self.plugins.processes().into_iter().unzip();
        processes.extend(plugin_processes);
        let mut number = 0;
        self.beginning.send_modify(|begun| {
            *begun += 1;
            number = *begun;
        });
        let (sample, read) = self
            .blocking
            .blocking(move || {
                let sample = system.sample_disks(number, &folders, &settled);
                (sample, system.read(&cgroup, &inputs, &processes))
            })
            .await;
        let split = browser_count.min(read.browsers.len());
        let (browser_reads, plugin_reads) = read.browsers.split_at(split);
        let browsers_total: u64 = browser_reads.iter().sum();
        let browser_footprints: Vec<(u64, u64)> = browser_ids
            .into_iter()
            .zip(browser_reads.iter().copied())
            .collect();
        self.shares
            .measured_browsers(browser_sample, &browser_footprints);
        let plugin_footprints: Vec<(u64, u64)> = plugin_ids
            .into_iter()
            .zip(plugin_reads.iter().copied())
            .collect();
        self.plugins.measured(&plugin_footprints);
        for filesystem in &sample.filesystems {
            let was = before
                .iter()
                .find(|(folders, _)| {
                    folders
                        .iter()
                        .any(|folder| filesystem.folders.contains(folder))
                })
                .map_or(StorageLevel::Normal, |(_, level)| *level);
            log_change(filesystem, was);
        }
        let levels = sample
            .filesystems
            .iter()
            .map(|filesystem| (filesystem.folders.clone(), filesystem.level))
            .collect();
        self.settling.send_replace(settled);
        self.stored.send_replace(Arc::new(sample));
        (read, browsers_total, levels)
    }

    /// The governor's settings from `machine`, the engine's snapshot of
    /// the machine's settings; the built-in values when they cannot be
    /// read, as the warning logged once per snapshot says, `unread` being
    /// the last snapshot it warned of.
    fn resolved<'a>(
        &'a self,
        machine: &'a Arc<MachineSettings>,
        unread: &mut Option<Arc<MachineSettings>>,
    ) -> &'a Resolved {
        match machine.resolved() {
            Ok(settings) => settings,
            Err(error) => {
                if !unread
                    .as_ref()
                    .is_some_and(|warned| Arc::ptr_eq(warned, machine))
                {
                    tracing::warn!(%error, "the governor's settings cannot be read: it samples on their built-in values");
                    *unread = Some(Arc::clone(machine));
                }
                &self.defaults
            }
        }
    }
}

/// Logs `filesystem`'s change of level from `was`: at warning when it got
/// worse, at info on the way back.
fn log_change(filesystem: &Filesystem, was: StorageLevel) {
    let folder = filesystem
        .folders
        .first()
        .map(|folder| folder.display().to_string())
        .unwrap_or_default();
    let (level, free) = (filesystem.level.as_str(), filesystem.free);
    if filesystem.level > was {
        tracing::warn!(
            folder,
            level,
            free_bytes = free,
            was = was.as_str(),
            "a filesystem the Runs write to changed storage level"
        );
    } else if filesystem.level < was {
        tracing::info!(
            folder,
            level,
            free_bytes = free,
            was = was.as_str(),
            "a filesystem the Runs write to changed storage level"
        );
    }
}

/// `busy` in percent of `elapsed` on each of `threads`.
fn percent(busy: Duration, elapsed: Duration, threads: usize) -> u64 {
    let available = elapsed.as_nanos() * threads as u128;
    if available == 0 {
        return 0;
    }
    u64::try_from(busy.as_nanos() * 100 / available).unwrap_or(u64::MAX)
}

/// The Tokio workers' busy time since the runtime started, all added up.
fn tokio_busy() -> Duration {
    let metrics = tokio::runtime::Handle::current().metrics();
    (0..metrics.num_workers())
        .map(|worker| metrics.worker_total_busy_duration(worker))
        .sum()
}

/// The sample of `read`, with `browsers`, what the browsers counted used.
fn info(
    limits: &Limits,
    (read, browsers): (&SystemReading, u64),
    decision: &Decision,
    cpu: CpuReading,
    in_use: [u32; 3],
) -> SystemInfo {
    let kind = |index: usize| KindConcurrency {
        floor: limits.bounds[index].floor,
        ceiling: limits.bounds[index].ceiling.max(limits.bounds[index].floor),
        target: decision.targets[index],
        in_use: in_use[index],
    };
    SystemInfo {
        level: decision.level,
        pressure_source: decision.source,
        last_resort: decision.last_resort,
        memory: MemoryReading {
            allowance: read.allowance,
            allowance_source: read.allowance_source,
            used: read.used,
            browsers,
            host: read.host,
        },
        cpu,
        concurrency: Concurrency {
            http: kind(0),
            browser_page: kind(1),
            model_call: kind(2),
        },
    }
}

#[cfg(test)]
mod tests;
