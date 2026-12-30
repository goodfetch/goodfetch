//! A Run's browser pool (ADR 0040, ADR 0037's SA-09): the browsers the
//! engine launched for one Run, never for another, and the browser
//! context each of the Run's Sessions holds in one of them. A Session takes
//! a seat in the first browser of its Run with room under
//! `governor.browser.contexts_per_process`, or in a browser launched for
//! it; one of a per-process Fingerprint method gets a browser of its own.
//!
//! A browser is recycled past `governor.browser.memory_cap` at any time,
//! after `governor.browser.recycle_pages` requests when set, past
//! `governor.browser.memory_growth` percent of its warm-up size once it has
//! served `governor.browser.warm_up_pages` requests since its open pages last
//! reached a new high-water mark and a governor sample begun afterward has
//! settled its warm-up baseline, or once it held no open page for
//! `governor.browser.recycle_idle`, the time a Session spends seated in it
//! or opening a page there not counted (ADRs 0040, 0143). Recycled, it opens no new program
//! page: each of its Sessions takes its next page in another browser, launched for it
//! when none has room, carrying its cookies and `localStorage` there (ADR
//! 0040: a Session is not its browser); the pages a Session left behind
//! stay open where they are, and the recycled browser closes once none is
//! left, taking along the cookies and storage of a Session that had not
//! moved yet. A page the engine opens for itself counts and moves a Session
//! as a program's does, unless a move would race a program's navigation:
//! it then opens beside that navigation, in a recycled browser that does not
//! close yet, and the Session's next page moves it. A browser holding a page
//! in a Human pause, under a person in the Live view or under a raw CDP
//! attach is recycled only once that page is released. A Borrowed browser
//! never enters the pool, so it is neither recycled nor counted.
//!
//! Once launched, each browser joins the engine's Resource governor, which
//! counts its memory in its Run's footprint and, while memory is critical,
//! sheds it (ADR 0040's shedding ladder): a browser it sheds is recycled,
//! so one with no open page closes at once. A Session being seated or
//! opening a page counts as an open page there, so the governor never
//! sheds a browser under a Session that is opening its first page.
//!
//! Size: one concern, a Run's browsers and the seats its Sessions hold in
//! them, kept whole so seating, recycling, moving, evacuating and closing run
//! one whole operation at a time through one seat actor.

mod rules;

use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use crate::sync::{Mutex as SyncMutex, MutexGuard};

use goodfetch_engine::CALLER;
use goodfetch_engine::CallError;
use goodfetch_engine::browser_cache::{
    BrowserChoice, BrowserSource, Pins, Platform, browser_source,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::{Dns, HostMapping, ResolverConfiguration};
use goodfetch_engine::governor::{BrowserUse, GovernedBrowser, PageHold};
use goodfetch_engine::home::Home;
use goodfetch_engine::host_name;
use goodfetch_engine::local_addresses::{self, BlockSizes, LocalAddresses, Rotation, Unavailable};
use goodfetch_engine::runs::outcome::record_panicked;
use goodfetch_engine::settings::{RunSettings, Values};
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::tls::{CertificateExceptions, ClientCertificates, PinBook, Trust};
use goodfetch_protocol::connection::{PanicEnded, WaitedFor};
use goodfetch_protocol::egress::EGRESS_LOCAL_ADDRESSES;
use goodfetch_protocol::tls::{TLS_ACCEPT_INVALID_CERTS, TLS_CLIENT_CERTIFICATES, TLS_TRUSTED_CAS};
use tokio::sync::{OnceCell, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::CdpUrl;
use crate::cdp::carried::Carried;
use crate::cdp::driver::{
    Behind, BorrowedBrowser, BorrowedCloseBudget, BorrowedSource, CookieOp, LocalBrowser, Lost,
    OpenedBorrowedTargets, Origins, PageDriver, SessionDriver, SessionEgress, Visibility,
};
use crate::cdp::launch::{LaunchMode, Launcher, LocalBrowserConfig, Window};
use crate::egress_relay::application_settings::ApplicationSettings;
use crate::egress_relay::authority::Authority;
use crate::egress_relay::{Local, RelayTls};
use crate::emulation::SessionEmulation;
use crate::errors::browser_panicked;
pub(crate) use rules::Placement;
use rules::{Limits, Opens, PlacementQuery, Seats, Stage, Use};

/// How a Session's seat is placed in its Run's browser pool: shared with
/// other Sessions of the Run, or in a browser process of its own, which
/// alone may enable browser-wide Global Privacy Control (`gpc`, ADR 0048),
/// launch on an in-place Profile directory (ADR 0056, ticket #737), or pass
/// a Session-specific `--user-agent` (`user_agent`, #4001).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BrowserPlacement {
    /// Shares the first browser of the Run with room.
    Shared,
    /// A browser process of its own, never shared with another Session.
    OwnProcess {
        gpc: bool,
        profile: Option<crate::profile_directory::ProfileDirectory>,
        user_agent: Option<String>,
    },
}

impl BrowserPlacement {
    const fn rule(&self) -> Placement {
        match self {
            Self::Shared => Placement::Shared,
            Self::OwnProcess { .. } => Placement::OwnProcess,
        }
    }

    const fn gpc(&self) -> bool {
        matches!(self, Self::OwnProcess { gpc: true, .. })
    }

    fn profile(&self) -> Option<&crate::profile_directory::ProfileDirectory> {
        match self {
            Self::OwnProcess { profile, .. } => profile.as_ref(),
            Self::Shared => None,
        }
    }

    fn user_agent(&self) -> Option<&str> {
        match self {
            Self::OwnProcess { user_agent, .. } => user_agent.as_deref(),
            Self::Shared => None,
        }
    }
}

/// Why a Session's local addresses cannot be held.
#[derive(Debug)]
pub(crate) enum LocalFailure {
    /// `egress.local_addresses` gives no address now.
    Unavailable(Unavailable),
    /// The system's resolver configuration cannot be read.
    Unreadable(String),
}

/// A Run's browser pool. Clones share it.
#[derive(Clone)]
pub(crate) struct Pool {
    shared: Arc<Shared>,
}

/// A browser of the Run that quit or crashed, which the pool took out of
/// service, for the Sessions seated in it to take.
#[derive(Debug)]
pub(crate) struct BrowserLoss {
    /// Where it was.
    pub(crate) at: LostAt,
    /// How it ended: a quit or a crash.
    pub(crate) lost: Lost,
}

/// Where a browser that ended was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LostAt {
    /// The pool's browser of this number.
    Browser(u64),
    /// The Borrowed browser of the seat of this number, its one Session's.
    Borrowed { seat: u64 },
}

impl LostAt {
    /// The number its pages' browser goes by in the pool.
    pub(crate) fn browser(self) -> u64 {
        match self {
            Self::Browser(number) => number,
            Self::Borrowed { .. } => BORROWED,
        }
    }
}

/// How many browser losses wait for the Sessions unread: one per browser
/// the Run launched at most, past which a follower waits.
const LOSSES: usize = 16;

struct Shared {
    run: Arc<BrowserRun>,
    /// How its browsers start.
    launcher: Launcher,
    home: Home,
    pins: Arc<Pins>,
    limits: Limits,
    /// The egress relay's certificate authority, when the Run lists an
    /// invalid-certificate exception: every browser of the Run trusts it,
    /// and every Session's relay signs with it (ADR 0042).
    authority: Option<Arc<Authority>>,
    /// The Run's exceptions, which every Session's relay shares, so a host
    /// stopped as a changed key stays stopped for the whole Run.
    exceptions: CertificateExceptions,
    /// The Run's client certificates (`tls.client_certificates`), which every
    /// Session's relay shares so each listed domain's key is resolved at most
    /// once per Run.
    client_certificates: ClientCertificates,
    /// The authorities the Run's `tls.trusted_cas` trusts, read once.
    trust: OnceCell<Trust>,
    /// The Run's `egress.local_addresses`, which each Session draws its
    /// addresses from (ADR 0044).
    rotation: Option<Arc<Rotation>>,
    /// The engine's resolution its Sessions with local addresses resolve
    /// through, read from the system's configuration once.
    dns: OnceCell<Result<Dns, String>>,
    browsers: SyncMutex<Browsers>,
    /// Where each browser that quit or crashed goes, for its Sessions.
    losses: mpsc::Sender<BrowserLoss>,
    /// Bumped whenever any browser of the pool transitions out of `Serving`
    /// (recycled, shed, or lost), so Spare pages sitting in that browser
    /// close immediately and let it drain (ADR 0143; #2182).
    recycled: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct Browsers {
    /// Each browser by its number, in launch order.
    list: BTreeMap<u64, Pooled>,
    /// The highest number a browser took.
    last: u64,
    /// The highest number a seat took.
    seats: u64,
    /// The count in Usage of each browser's crash, made once, kept past
    /// the browser's own entry: one per browser the Run launched at most.
    crashes_counted: BTreeMap<u64, Arc<OnceCell<()>>>,
    /// Each Borrowed browser a seat reached, outside the pool's own, whose
    /// owner stops with the Run.
    borrowed: Vec<Arc<BorrowedBrowser>>,
    /// One shared Borrowed browser connection per `running_browser` user data
    /// directory for the Run's life (ADR 0056; ticket #742): approved once,
    /// never reopened in a loop.
    running: BTreeMap<std::path::PathBuf, Arc<BorrowedBrowser>>,
}

/// Handle by which a closing browser asks a seated Session's place actor to
/// evacuate it without holding a strong reference to the seat.
#[derive(Clone)]
struct Evacuator {
    tx: mpsc::WeakSender<(u64, oneshot::Sender<()>)>,
}

impl Evacuator {
    async fn evacuate(&self, number: u64) {
        let Some(tx) = self.tx.upgrade() else {
            return;
        };
        let (answer, answered) = oneshot::channel();
        if tx.send((number, answer)).await.is_ok() {
            // An actor that ended holds no context to evacuate.
            let _ = answered.await;
        }
    }
}

/// A browser of the pool.
struct Pooled {
    browser: Arc<LocalBrowser>,
    /// Whether it is a Session's own process.
    own: bool,
    /// How it shows its pages.
    window: Window,
    /// Whether it launched with `standard` or `stealth` switches (#4621).
    mode: LaunchMode,
    /// The seats in it, by their number.
    seated: BTreeMap<u64, Evacuator>,
    /// Requests served, open-page high-water mark, warm-up and footprint.
    usage: Use,
    /// Its open pages, by the number of the seat that opened each.
    open: BTreeMap<u64, usize>,
    /// How many of its pages are held.
    held: usize,
    /// How many of its held pages a person controls in the Live view.
    persons: usize,
    /// Its place in the Resource governor, once launched.
    governed: Option<GovernedBrowser>,
    /// How many Sessions are being seated in it or opening a page there,
    /// which keeps it from being idle or closing.
    opening: usize,
    /// Where it is in its life.
    stage: Stage,
    /// Counts each time it went from no open or opening page to one, so an
    /// idle wait started before knows it was outlived.
    busy: u64,
    /// Whether an idle wait is on.
    waiting: bool,
    /// Whether its connection is followed, for a quit or a crash.
    followed: bool,
}

impl Pooled {
    fn open_pages(&self) -> usize {
        self.open.values().sum()
    }

    /// Reports its use to the Resource governor, which sheds it at
    /// critical unless it is held.
    fn report(&self) {
        let Some(governed) = &self.governed else {
            return;
        };
        let held = if self.persons > 0 {
            PageHold::Person
        } else if self.held > 0 {
            PageHold::Held
        } else {
            PageHold::None
        };
        governed.report(BrowserUse {
            open_pages: self.open_pages() + self.opening,
            held,
        });
    }
}

/// The ALPS payload of the build the Run's browsers launch, captured when
/// it was pinned: none for an installed browser, which no capture names.
fn application_settings_of(pins: &Pins) -> ApplicationSettings {
    match browser_source(
        Platform::current(),
        &BrowserChoice::Default,
        &BTreeMap::new(),
    ) {
        BrowserSource::Pinned { name, platform, .. } => pins
            .browser(name, platform)
            .map(|pinned| pinned.application_settings.clone())
            .unwrap_or_default(),
        BrowserSource::Installed { .. } => ApplicationSettings::new(),
    }
}

/// Locks `mutex`, ending its Run if an earlier panic interrupted it (ADR 0148).
fn lock<T>(mutex: &SyncMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl Pool {
    /// The browser pool of `run`, whose browsers `launcher` starts from the
    /// Browser cache of `home` and the builds `pins` names, and where each
    /// of its browsers that quits or crashes goes, out of service already.
    pub(crate) fn new(
        run: Arc<BrowserRun>,
        launcher: Launcher,
        home: Home,
        pins: Pins,
    ) -> (Self, mpsc::Receiver<BrowserLoss>) {
        let (losses, lost) = mpsc::channel(LOSSES);
        let limits = Limits::of(run.identity.settings().map(RunSettings::resolved));
        let exceptions = exceptions_of(&run);
        let client_certificates = client_certificates_of(&run);
        let authority = authority_of(&run, &exceptions);
        let rotation = run
            .identity
            .settings()
            .and_then(|settings| Rotation::of(settings.resolved()))
            .map(Arc::new);
        let browsers = SyncMutex::owned(Browsers::default(), run.identity.owner().state_owner());
        let pool = Self {
            shared: Arc::new(Shared {
                run,
                launcher,
                home,
                pins: Arc::new(pins),
                limits,
                authority,
                exceptions,
                client_certificates,
                trust: OnceCell::new(),
                rotation,
                dns: OnceCell::new(),
                browsers,
                losses,
                recycled: tokio::sync::watch::Sender::new(0),
            }),
        };
        pool.follow_samples();
        (pool, lost)
    }

    /// Follows the connection of the browser `number`, once it came up and
    /// once per browser, until it is lost: a browser that quit or crashed
    /// is taken out of service at once, whether or not it holds a page, and
    /// its loss goes to its Sessions (spec #594's S8 and S9; ADR 0040). One
    /// whose own events' reader fell behind is taken out of service too,
    /// once, with no loss for its Sessions (#3261). The follower is a task
    /// of the browser's owner, so it ends with the browser (ADR 0146). A
    /// panic of one of that owner's tasks is the browser's crash, which
    /// [`Self::watch_panics`] tells.
    fn follow(&self, number: u64) {
        let browser = {
            let mut browsers = lock(&self.shared.browsers);
            let Some(pooled) = browsers.list.get_mut(&number) else {
                return;
            };
            if pooled.followed {
                return;
            }
            pooled.followed = true;
            Arc::clone(&pooled.browser)
        };
        let behind = Behind::Launched(Arc::clone(&browser));
        self.watch_panics(LostAt::Browser(number), behind.clone());
        let pool = self.clone();
        let tasks = self.shared.run.identity.starting_on(browser.tasks());
        let stopping = browser.tasks().child_token();
        tasks.spawn(async move {
            let lost = {
                let mut ended = pin!(browser.ended());
                let mut fell_behind = pin!(browser.root_fell_behind());
                let mut retired = false;
                loop {
                    tokio::select! {
                        () = stopping.cancelled() => return,
                        lost = &mut ended => break lost,
                        () = &mut fell_behind, if !retired => {
                            retired = true;
                            pool.root_fell_behind(number);
                        }
                    }
                }
            };
            drop(browser);
            // A panicked browser's loss is its panic watch's to tell.
            if !behind.has_panicked() {
                pool.lost(LostAt::Browser(number), lost).await;
            }
        });
    }

    /// Follows the Borrowed browser of the seat `seat`, `browser`, until its
    /// connection ends: a quit, since the engine sees no exit of a browser it
    /// did not launch (decision 11), which goes to the seat's Session. The
    /// follower is a task of the browser's owner (ADR 0146); a panic of one
    /// of that owner's tasks is the browser's crash, which
    /// [`Self::watch_panics`] tells.
    fn follow_borrowed(&self, seat: u64, browser: Arc<BorrowedBrowser>) {
        if !browser.begin_following() {
            return;
        }
        let behind = Behind::Borrowed(Arc::clone(&browser));
        self.watch_panics(LostAt::Borrowed { seat }, behind.clone());
        let pool = self.clone();
        let tasks = self.shared.run.identity.starting_on(browser.tasks());
        let stopping = browser.tasks().child_token();
        tasks.spawn(async move {
            let lost = tokio::select! {
                () = stopping.cancelled() => return,
                lost = browser.ended() => lost,
            };
            drop(browser);
            // A panicked browser's loss is its panic watch's to tell.
            if !behind.has_panicked() {
                pool.lost(LostAt::Borrowed { seat }, lost).await;
            }
        });
    }

    /// Follows the owner of the browser at `at`, `browser`, as a task of
    /// the Run, until the owner or the Run stops: a panic of one of the
    /// owner's tasks is the browser's crash (ADR 0148). The Run trace
    /// records `engine_panicked` with `ended: browser`; the engine closes
    /// the browser, or its connection to a Borrowed one, as crashed, so
    /// its pages raise `page_crashed`; then its loss, a crash with no exit,
    /// goes to its Sessions, as a real crash's does. The Run goes on. The
    /// watch is the Run's, since it waits for the browser's owner to stop.
    fn watch_panics(&self, at: LostAt, browser: Behind) {
        let pool = self.clone();
        let run = Arc::clone(&self.shared.run);
        let span = run.identity.span().clone();
        let stopping = run.identity.owner().child_token();
        let task = async move {
            let Some(crash_report) = browser.wait_for_panic(stopping).await else {
                return;
            };
            let error = browser_panicked(run.identity.metrics(), crash_report.as_deref());
            tracing::error!(
                ?at,
                %error,
                "a task of the browser's owner panicked: the engine treats the browser as crashed"
            );
            // The Run trace holds the Error code no reply carries (ADR 0072).
            record_panicked(&run.identity, PanicEnded::Browser);
            browser.treat_as_crashed();
            browser.stop().await;
            pool.lost(at, Lost::BrowserCrashed(None)).await;
        };
        self.shared.run.identity.spawn(task.instrument(span));
    }

    /// A browser of the Run ended at `at`, as `lost` says: one that quit or
    /// crashed opens no page any more and closes once none is left, and
    /// its loss goes to the Sessions; one the engine closed was meant to.
    async fn lost(&self, at: LostAt, lost: Lost) {
        if !matches!(lost, Lost::BrowserQuit | Lost::BrowserCrashed(_)) {
            return;
        }
        if let LostAt::Browser(number) = at {
            let mut browsers = lock(&self.shared.browsers);
            if let Some(pooled) = browsers.list.get_mut(&number)
                && pooled.stage == Stage::Serving
            {
                tracing::warn!(
                    browser = number,
                    ?lost,
                    "a browser of the Run was lost: it opens no page any more"
                );
                pooled.stage = Stage::Retiring;
            }
            self.settle(&mut browsers, number);
        }
        // The Sessions stop following with their Run, and an unread loss
        // goes with it.
        let _ = self.shared.losses.send(BrowserLoss { at, lost }).await;
    }

    /// The count in Usage of the crash of the browser `number`: made once
    /// per browser, by the first of its Sessions and pages to take it, which
    /// every other waits on.
    fn crash_count(&self, number: u64) -> Arc<OnceCell<()>> {
        Arc::clone(
            lock(&self.shared.browsers)
                .crashes_counted
                .entry(number)
                .or_default(),
        )
    }

    /// What the Sessions' egress relays take of the Run's TLS settings:
    /// its authority, when it lists an exception, its exceptions and the
    /// authorities it trusts.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the trust's files to the next call.
    pub(crate) async fn relay_tls(&self) -> RelayTls {
        let shared = &self.shared;
        let trust = shared
            .trust
            .get_or_init(|| async {
                match shared.run.identity.settings() {
                    Some(settings) => {
                        Trust::of(settings.resolved(), shared.run.identity.owner()).await
                    }
                    None => Trust::default_roots(),
                }
            })
            .await
            .clone();
        RelayTls {
            authority: shared.authority.clone(),
            exceptions: shared.exceptions.clone(),
            trust,
            client_certificates: shared.client_certificates.clone(),
            application_settings: Arc::new(application_settings_of(&shared.pins)),
        }
    }

    /// The local addresses of a Session whose own settings are `own`, at the
    /// `ordinal`-th position of the Run's rotation when `own` does not set
    /// `egress.local_addresses`, which the Session binding it holds for its
    /// life, and the engine's resolution its relay resolves through from them;
    /// none when neither sets `egress.local_addresses` (or `own` clears it
    /// with `null`). A Session's own `egress.local_addresses` is checked as
    /// at Run start (`Rotation::check`) before picking its address. The same
    /// position draws the same addresses again, as a Session reopened from
    /// run state does.
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: the addresses give none now, such as an address the
    /// host does not hold or an interface that lost its addresses, or the
    /// system's resolver configuration cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves a started read of the host to finish.
    pub(crate) async fn local(
        &self,
        own: &Values,
        ordinal: u64,
    ) -> Result<Option<Local>, LocalFailure> {
        let shared = &self.shared;
        let (addresses, device) = match own.get(EGRESS_LOCAL_ADDRESSES.name) {
            Some(serde_json::Value::Null) => return Ok(None),
            Some(value) => {
                let parsed = LocalAddresses::parse(value)
                    .expect("invariant: `egress.local_addresses` was validated by `Values::read`");
                let blocks = shared
                    .run
                    .identity
                    .settings()
                    .map(|settings| BlockSizes::of(settings.resolved()))
                    .unwrap_or_default();
                let rotation = Rotation::new(parsed, blocks);
                let (addresses, device) = shared
                    .run
                    .identity
                    .owner()
                    .blocking(move || {
                        rotation.check(&local_addresses::System)?;
                        let addresses = rotation.session(&local_addresses::System, 0)?;
                        let device = local_addresses::Device::of(rotation.interface());
                        Ok((addresses, device))
                    })
                    .await
                    .map_err(LocalFailure::Unavailable)?;
                (addresses, device)
            }
            None => {
                let Some(rotation) = &shared.rotation else {
                    return Ok(None);
                };
                let rotation = Arc::clone(rotation);
                let (addresses, device) = shared
                    .run
                    .identity
                    .owner()
                    .blocking(move || {
                        let addresses = rotation.session(&local_addresses::System, ordinal)?;
                        let device = local_addresses::Device::of(rotation.interface());
                        Ok((addresses, device))
                    })
                    .await
                    .map_err(LocalFailure::Unavailable)?;
                (addresses, device)
            }
        };
        let clock = shared.run.identity.clock();
        let state_owner = shared.run.identity.owner().state_owner();
        let dns = shared
            .dns
            .get_or_init(|| async {
                shared
                    .run
                    .identity
                    .owner()
                    .blocking(ResolverConfiguration::system)
                    .await
                    .map(|configuration| {
                        Dns::owned(HostMapping::default(), configuration, clock, state_owner)
                    })
                    .map_err(|unreadable| unreadable.to_string())
            })
            .await
            .clone()
            .map_err(LocalFailure::Unreadable)?;
        Ok(Some(Local {
            addresses,
            device,
            dns,
        }))
    }

    fn run(&self) -> &Arc<BrowserRun> {
        &self.shared.run
    }

    fn allocate_seat(&self) -> u64 {
        let mut browsers = lock(&self.shared.browsers);
        browsers.seats += 1;
        browsers.seats
    }

    fn register_borrowed(&self, browser: Arc<BorrowedBrowser>) {
        lock(&self.shared.browsers).borrowed.push(browser);
    }

    fn get_or_register_running(
        &self,
        data_dir: std::path::PathBuf,
        cdp_url: CdpUrl,
    ) -> Arc<BorrowedBrowser> {
        let mut browsers = lock(&self.shared.browsers);
        if let Some(existing) = browsers.running.get(&data_dir)
            && !existing.is_stopped()
        {
            Arc::clone(existing)
        } else {
            let created = Arc::new(BorrowedBrowser::new(
                Arc::clone(&self.shared.run),
                BorrowedSource::RunningBrowser(cdp_url),
            ));
            browsers.borrowed.push(Arc::clone(&created));
            browsers.running.insert(data_dir, Arc::clone(&created));
            created
        }
    }

    /// Seats `seat_number` in a browser under `placement`: the first of the Run
    /// with room, or one launched for it, returning the RAII [`Opening`] guard
    /// that keeps it non-idle until dropped.
    fn place(
        &self,
        seat_number: u64,
        placement: &BrowserPlacement,
        (window, mode): (Window, LaunchMode),
        evacuator: Evacuator,
    ) -> (u64, Arc<LocalBrowser>, Opening) {
        let mut browsers = lock(&self.shared.browsers);
        let found = rules::place(
            browsers.list.iter().map(|(number, pooled)| {
                (
                    *number,
                    Seats {
                        contexts: u64::try_from(pooled.seated.len()).unwrap_or(u64::MAX),
                        // A browser whose connection ended takes no Session,
                        // even before its follower took it out of service.
                        retiring: pooled.stage != Stage::Serving || pooled.browser.is_lost(),
                        own: pooled.own,
                        window: pooled.window,
                        mode: pooled.mode,
                    },
                )
            }),
            PlacementQuery {
                placement: placement.rule(),
                window,
                mode,
            },
            &self.shared.limits,
        );
        let number = found.unwrap_or_else(|| {
            browsers.last += 1;
            let number = browsers.last;
            browsers.list.insert(
                number,
                Pooled {
                    browser: Arc::new(LocalBrowser::new(LocalBrowserConfig {
                        run: Arc::clone(&self.shared.run),
                        launcher: self.shared.launcher.clone(),
                        home: self.shared.home.clone(),
                        pins: Arc::clone(&self.shared.pins),
                        number,
                        window,
                        mode,
                        authority: self.shared.authority.clone(),
                        gpc: placement.gpc(),
                        profile: placement.profile().cloned(),
                        user_agent: placement.user_agent().map(str::to_owned),
                    })),
                    own: placement.rule() == Placement::OwnProcess,
                    window,
                    mode,
                    seated: BTreeMap::new(),
                    usage: Use::default(),
                    open: BTreeMap::new(),
                    held: 0,
                    persons: 0,
                    governed: None,
                    opening: 0,
                    stage: Stage::Serving,
                    busy: 0,
                    waiting: false,
                    followed: false,
                },
            );
            number
        });
        let pooled = browsers
            .list
            .get_mut(&number)
            .expect("invariant: the browser was just found or made");
        pooled.seated.insert(seat_number, evacuator);
        let browser = Arc::clone(&pooled.browser);
        Self::begin_opening_in(&mut browsers, number);
        self.settle(&mut browsers, number);
        (
            number,
            browser,
            Opening {
                pool: self.clone(),
                number,
            },
        )
    }

    fn begin_opening(&self, number: u64) {
        Self::begin_opening_in(&mut lock(&self.shared.browsers), number);
    }

    fn begin_opening_in(browsers: &mut Browsers, number: u64) {
        if let Some(pooled) = browsers.list.get_mut(&number) {
            if pooled.open_pages() == 0 && pooled.opening == 0 {
                pooled.busy += 1;
            }
            pooled.opening += 1;
            pooled.report();
        }
    }

    fn end_opening_on_drop(&self, number: u64) {
        let Some(mut browsers) = self.shared.browsers.lock_on_drop() else {
            return;
        };
        if let Some(pooled) = browsers.list.get_mut(&number) {
            pooled.opening -= 1;
        }
        self.settle(&mut browsers, number);
    }

    fn is_browser_recycled(&self, number: u64) -> bool {
        lock(&self.shared.browsers)
            .list
            .get(&number)
            .is_none_or(|pooled| pooled.stage != Stage::Serving)
    }

    fn record_request_served(&self, number: u64) {
        let mut browsers = lock(&self.shared.browsers);
        if let Some(pooled) = browsers.list.get_mut(&number) {
            let open_pages = pooled.open_pages();
            let samples_begun = self.shared.run.governor.share().browser_samples_begun();
            pooled
                .usage
                .record_request(open_pages, samples_begun, &self.shared.limits);
            pooled.report();
        }
        self.judge_pages(&mut browsers, number);
    }

    fn begin_hold(&self, number: u64, by: PageHold) {
        let mut browsers = lock(&self.shared.browsers);
        if let Some(pooled) = browsers.list.get_mut(&number) {
            pooled.held += 1;
            if by == PageHold::Person {
                pooled.persons += 1;
            }
            pooled.report();
        }
    }

    fn end_hold_on_drop(&self, number: u64, by: PageHold) {
        let Some(mut browsers) = self.shared.browsers.lock_on_drop() else {
            return;
        };
        if let Some(pooled) = browsers.list.get_mut(&number) {
            pooled.held -= 1;
            if by == PageHold::Person {
                pooled.persons -= 1;
            }
        }
        self.settle(&mut browsers, number);
    }

    #[cfg(test)]
    fn browser(&self, number: u64) -> Option<Arc<LocalBrowser>> {
        lock(&self.shared.browsers)
            .list
            .get(&number)
            .map(|pooled| Arc::clone(&pooled.browser))
    }

    /// How many browsers of the Run are currently draining (retiring or closing).
    fn draining(browsers: &Browsers) -> u64 {
        u64::try_from(
            browsers
                .list
                .values()
                .filter(|pooled| pooled.stage != Stage::Serving)
                .count(),
        )
        .unwrap_or(u64::MAX)
    }

    /// Retires browser `number` for `why`, records its metric and settles it.
    fn retire(&self, browsers: &mut Browsers, number: u64, why: rules::Recycle) {
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return;
        };
        tracing::info!(
            browser = number,
            ?why,
            footprint = ?pooled.usage.footprint(),
            warm_up = ?pooled.usage.warm_up(),
            "a browser of the Run is recycled"
        );
        self.shared
            .run
            .identity
            .metrics()
            .browser_recycled(why.as_str());
        pooled.stage = Stage::Retiring;
        self.shared.recycled.send_modify(|n| *n += 1);
        self.settle(browsers, number);
    }

    /// Judges `recycle_pages` alone for browser `number`, with no memory read,
    /// returning `true` if the browser moved to [`Stage::Retiring`].
    fn judge_pages(&self, browsers: &mut Browsers, number: u64) -> bool {
        let draining = Self::draining(browsers);
        let Some(pooled) = browsers.list.get(&number) else {
            return false;
        };
        if pooled.stage != Stage::Serving {
            return false;
        }
        let Some(why) = rules::recycle_pages(
            &pooled.usage,
            pooled.held > 0,
            draining,
            &self.shared.limits,
        ) else {
            return false;
        };
        self.retire(browsers, number, why);
        true
    }

    /// Judges each serving browser's memory on every governor sample, using
    /// the governor's last measure per browser with no process walk of its own
    /// (ADRs 0040, 0143).
    fn follow_samples(&self) {
        let pool = self.clone();
        let mut samples = self.shared.run.governor.share().samples();
        let stopping = self.shared.run.identity.owner().child_token();
        self.shared.run.identity.spawn(async move {
            loop {
                tokio::select! {
                    () = stopping.cancelled() => return,
                    changed = samples.changed() => if changed.is_err() { return },
                }
                let _ = *samples.borrow_and_update();
                pool.judge_on_sample();
            }
        });
    }

    /// Records the governor's latest measured footprint for each serving
    /// browser that has served at least one request and retires any that now
    /// meets its recycle rule.
    fn judge_on_sample(&self) {
        let mut browsers = lock(&self.shared.browsers);
        let numbers: Vec<u64> = browsers.list.keys().copied().collect();
        for number in numbers {
            let _ = self.judge_in(&mut browsers, number);
        }
    }

    /// Where the browser `number` is once judged on its request count and
    /// the governor's latest measured footprint, with no process walk of its
    /// own: recycled if it was already, or if it reached its pages, grew past
    /// its warm-up or passed its memory cap; closing once it left the pool.
    fn judged(&self, number: u64) -> Stage {
        let mut browsers = lock(&self.shared.browsers);
        self.judge_in(&mut browsers, number)
    }

    /// Evaluates browser `number` under `browsers`, recording the governor's
    /// latest measured footprint once it has served a request and retiring it
    /// if its recycle rule triggers.
    fn judge_in(&self, browsers: &mut Browsers, number: u64) -> Stage {
        let draining = Self::draining(browsers);
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return Stage::Closing;
        };
        if pooled.stage != Stage::Serving {
            return pooled.stage;
        }
        if pooled.usage.served() > 0
            && let Some(footprint) = pooled
                .governed
                .as_ref()
                .and_then(GovernedBrowser::measured_footprint)
        {
            pooled
                .usage
                .record_footprint(footprint.sample, footprint.bytes);
        }
        let Some(why) = rules::recycle(
            &pooled.usage,
            pooled.held > 0,
            draining,
            &self.shared.limits,
        ) else {
            return pooled.stage;
        };
        self.retire(browsers, number, why);
        Stage::Retiring
    }

    /// Records a page of the seat `seat` opening in the browser `number`.
    fn page_opening_started(&self, number: u64, seat: u64) {
        let mut browsers = lock(&self.shared.browsers);
        if let Some(pooled) = browsers.list.get_mut(&number) {
            if pooled.open_pages() == 0 {
                pooled.busy += 1;
            }
            *pooled.open.entry(seat).or_default() += 1;
            let open_pages = pooled.open_pages();
            let samples_begun = self.shared.run.governor.share().browser_samples_begun();
            pooled
                .usage
                .record_request(open_pages, samples_begun, &self.shared.limits);
            pooled.report();
        }
        self.judge_pages(&mut browsers, number);
    }

    /// A page of the seat `seat` in the browser `number` closed.
    fn page_closed(&self, number: u64, seat: u64) {
        let Some(mut browsers) = self.shared.browsers.lock_on_drop() else {
            return;
        };
        if let Some(pooled) = browsers.list.get_mut(&number)
            && let Some(open) = pooled.open.get_mut(&seat)
        {
            *open -= 1;
            if *open == 0 {
                pooled.open.remove(&seat);
            }
        }
        self.settle(&mut browsers, number);
    }

    /// Whether the seat `seat` has an open page in the browser `number`.
    fn has_pages(&self, number: u64, seat: u64) -> bool {
        lock(&self.shared.browsers)
            .list
            .get(&number)
            .is_some_and(|pooled| pooled.open.contains_key(&seat))
    }

    /// The seat `seat` left the browser `number`.
    fn leave(&self, number: u64, seat: u64) {
        let mut browsers = lock(&self.shared.browsers);
        if let Some(pooled) = browsers.list.get_mut(&number) {
            pooled.seated.remove(&seat);
        }
        self.settle(&mut browsers, number);
    }

    /// As [`Self::leave`], for `Drop` clean-up that must not double-panic
    /// while unwinding.
    fn leave_on_drop(&self, number: u64, seat: u64) {
        let Some(mut browsers) = self.shared.browsers.lock_on_drop() else {
            return;
        };
        if let Some(pooled) = browsers.list.get_mut(&number) {
            pooled.seated.remove(&seat);
        }
        self.settle(&mut browsers, number);
    }

    /// Acts on what changed in the browser `number`: once recycled with no
    /// open, held or opening page it closes, on a task of the pool's Run,
    /// which waits for the browser's owner's stop; with none it waits to be
    /// idle, on a task of the browser's owner, which its close ends.
    fn settle(&self, browsers: &mut Browsers, number: u64) {
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return;
        };
        pooled.report();
        if pooled.stage == Stage::Closing
            || pooled.open_pages() > 0
            || pooled.held > 0
            || pooled.opening > 0
        {
            return;
        }
        if pooled.stage == Stage::Retiring {
            pooled.stage = Stage::Closing;
            let pool = self.clone();
            self.shared
                .run
                .identity
                .spawn(async move { pool.close(number).await });
        } else if !pooled.waiting {
            pooled.waiting = true;
            let (pool, busy) = (self.clone(), pooled.busy);
            let stopping = pooled.browser.tasks().child_token();
            let (clock, idle) = (self.shared.run.identity.clock(), self.shared.limits.idle);
            let tasks = self.shared.run.identity.starting_on(pooled.browser.tasks());
            tasks.spawn(async move {
                tokio::select! {
                    () = stopping.cancelled() => {}
                    () = clock.sleep(idle) => pool.idle(number, busy, idle),
                }
            });
        }
    }

    /// Has the Resource governor count and shed the browser `number`, once
    /// launched: shed, it is recycled (ADR 0040). The wait for the shed is a
    /// task of the browser's owner, which its close ends.
    fn govern(&self, number: u64) {
        let mut browsers = lock(&self.shared.browsers);
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return;
        };
        if pooled.governed.is_some() {
            return;
        }
        let Some(process) = pooled.browser.process() else {
            return;
        };
        let governed = self.shared.run.governor.share().browser(process);
        let shed = governed.shed();
        pooled.governed = Some(governed);
        pooled.report();
        let pool = self.clone();
        let stopping = pooled.browser.tasks().child_token();
        let tasks = self.shared.run.identity.starting_on(pooled.browser.tasks());
        tasks.spawn(async move {
            tokio::select! {
                () = stopping.cancelled() => {}
                () = shed => pool.shed(number),
            }
        });
    }

    /// The Resource governor shed the browser `number` while memory is
    /// critical: it is recycled, and closes at once with no open page.
    fn shed(&self, number: u64) {
        let mut browsers = lock(&self.shared.browsers);
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return;
        };
        if pooled.stage == Stage::Serving {
            tracing::info!(
                browser = number,
                "memory is critical: the governor recycles a browser of the Run"
            );
            self.shared.run.identity.metrics().browser_recycled("shed");
            pooled.stage = Stage::Retiring;
            self.shared.recycled.send_modify(|n| *n += 1);
        }
        self.settle(&mut browsers, number);
    }

    /// The reader of the browser `number`'s own events fell behind, so a
    /// worker or a page it attached meanwhile may wait for the engine
    /// forever: the browser opens no page any more and closes once none is
    /// left, its Sessions going to the next browser with their cookies and
    /// storage. It runs on meanwhile: no Session is crashed and no crash is
    /// charged (#3261).
    fn root_fell_behind(&self, number: u64) {
        let mut browsers = lock(&self.shared.browsers);
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return;
        };
        if pooled.stage == Stage::Serving {
            tracing::warn!(
                browser = number,
                "a browser of the Run lost some of its own events: it opens no page any more"
            );
            pooled.stage = Stage::Retiring;
            self.shared.recycled.send_modify(|n| *n += 1);
        }
        self.settle(&mut browsers, number);
    }

    /// The browser `number` held no open page for `idle` unless it was
    /// busy again since `busy`: it is recycled.
    fn idle(&self, number: u64, busy: u64, idle: Duration) {
        let mut browsers = lock(&self.shared.browsers);
        let Some(pooled) = browsers.list.get_mut(&number) else {
            return;
        };
        pooled.waiting = false;
        if pooled.busy == busy && pooled.open_pages() == 0 && pooled.stage == Stage::Serving {
            tracing::info!(
                browser = number,
                ?idle,
                "an idle browser of the Run is recycled"
            );
            self.shared.run.identity.metrics().browser_recycled("idle");
            pooled.stage = Stage::Retiring;
            self.shared.recycled.send_modify(|n| *n += 1);
        }
        self.settle(&mut browsers, number);
    }

    /// Subscribes to browser recycle events in this pool (ADR 0143; #2182).
    pub(crate) fn recycled(&self) -> tokio::sync::watch::Receiver<u64> {
        self.shared.recycled.subscribe()
    }

    /// Closes the browser `number`, each Session still seated in it taking
    /// its cookies and storage along for the browser it goes to next, and
    /// answers once the browser's owner stopped: the browser is gone, and
    /// every task it started ended (ADR 0146).
    async fn close(&self, number: u64) {
        let seated: Vec<Evacuator> = lock(&self.shared.browsers)
            .list
            .get(&number)
            .map(|pooled| pooled.seated.values().cloned().collect())
            .unwrap_or_default();
        for seat in seated {
            seat.evacuate(number).await;
        }
        let pooled = lock(&self.shared.browsers).list.remove(&number);
        if let Some(pooled) = pooled {
            pooled.browser.close().await;
        }
    }

    /// Stops the owner of each browser the pool still holds, its Run's
    /// launched ones and its Borrowed ones, as its Run stops: answers once
    /// each launched browser is gone, each Borrowed one's connection ended,
    /// and every task they started ended (ADR 0146).
    pub(crate) async fn stop(&self) {
        let (launched, borrowed) = {
            let mut browsers = lock(&self.shared.browsers);
            let launched: Vec<Arc<LocalBrowser>> = std::mem::take(&mut browsers.list)
                .into_values()
                .map(|pooled| pooled.browser)
                .collect();
            browsers.running.clear();
            (launched, std::mem::take(&mut browsers.borrowed))
        };
        let launched = launched.iter().map(|browser| browser.close());
        let borrowed = borrowed.iter().map(|browser| browser.stop());
        futures_util::future::join(
            futures_util::future::join_all(launched),
            futures_util::future::join_all(borrowed),
        )
        .await;
    }
}

/// A page open in a browser of the pool, until this value drops.
pub(crate) struct InBrowser {
    pool: Pool,
    number: u64,
    seat: u64,
    #[expect(
        clippy::disallowed_types,
        reason = "per-page active hold count, never locked or held across `.await` (ADR 0060)"
    )]
    holds: Arc<std::sync::atomic::AtomicU32>,
}

impl InBrowser {
    fn begin(pool: Pool, number: u64, seat: u64) -> Self {
        pool.page_opening_started(number, seat);
        #[expect(
            clippy::disallowed_types,
            reason = "active hold count on one page, never paired with any lock (ADR 0060)"
        )]
        let holds = Arc::new(std::sync::atomic::AtomicU32::new(0));
        Self {
            pool,
            number,
            seat,
            holds,
        }
    }

    /// The number of the page's browser in its Run's pool.
    pub(crate) fn browser(&self) -> u64 {
        self.number
    }

    /// Whether a Human pause, Live view, or raw CDP attach currently holds
    /// this page (ADR 0143: a held page closes on release instead of becoming
    /// a Spare page).
    pub(crate) fn is_held(&self) -> bool {
        self.holds.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    /// Whether the page's browser is being recycled or closed (no longer
    /// `Serving`, ADR 0143; #2182). Always `false` for Borrowed browsers
    /// (which are outside the pool and never recycled).
    pub(crate) fn is_recycled(&self) -> bool {
        if self.number == BORROWED {
            return false;
        }
        self.pool.is_browser_recycled(self.number)
    }

    /// Counts one more request served on this page's browser (ADR 0143:
    /// warm-up and `recycle_pages` count requests served on reused pages too).
    pub(crate) fn record_request_served(&self) {
        if self.number == BORROWED {
            return;
        }
        self.pool.record_request_served(self.number);
    }

    /// Holds the page's browser from being recycled or shed until the
    /// value drops: a Human pause or a raw CDP attach bound to its work
    /// item's lease, held by `PageHold::Held`, or a person in the Live view,
    /// by `PageHold::Person`, whose Run the governor's last resort stops
    /// last (ADR 0040).
    pub(crate) fn hold(&self, by: PageHold) -> Hold {
        self.pool.begin_hold(self.number, by);
        self.holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Hold {
            pool: self.pool.clone(),
            number: self.number,
            by,
            page_holds: Arc::clone(&self.holds),
        }
    }
}

impl Drop for InBrowser {
    fn drop(&mut self) {
        self.pool.page_closed(self.number, self.seat);
    }
}

/// A Session being seated in a browser of the pool or opening a page there,
/// until this value drops.
struct Opening {
    pool: Pool,
    number: u64,
}

impl Opening {
    fn begin(pool: Pool, number: u64) -> Self {
        pool.begin_opening(number);
        Self { pool, number }
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.pool.end_opening_on_drop(self.number);
    }
}

/// A held page's hold on its browser.
pub(crate) struct Hold {
    pool: Pool,
    number: u64,
    by: PageHold,
    #[expect(
        clippy::disallowed_types,
        reason = "per-page active hold count decremented on drop, never locked (ADR 0060)"
    )]
    page_holds: Arc<std::sync::atomic::AtomicU32>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.page_holds
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.pool.end_hold_on_drop(self.number, self.by);
    }
}

/// A Borrowed browser and its optional explicit browser context for a [`Seat`].
struct BorrowedSeat {
    browser: Arc<BorrowedBrowser>,
    context: Option<(String, bool)>,
}

/// A Session's seat in its Run's browser pool: the browser context it
/// holds now, in which browser, and what it carries between browsers.
pub(crate) struct Seat {
    shared: Arc<SeatShared>,
}

/// Lifecycle seal state of a borrowed [`Seat`]'s relayed browsers (#1329).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayedSeal {
    /// Accepting sibling `run.borrow()` relays; neither closing nor quitting.
    Open,
    /// Sealed for cooperative close, crash, panic, or Run end; a late
    /// `BrowserQuit` must not steal teardown from this path.
    Closing,
    /// Sealed for `BrowserQuit`; subsequent quit notifications observe
    /// `AlreadyQuitting` and close paths observe `None`.
    Quit,
}

/// Outcome of atomically releasing an optional relayed browser and attempting
/// to seal a borrowed [`Seat`] for `BrowserQuit` (#1329).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BorrowedQuitDecision {
    /// Keep the Session alive (either a live active sibling remains, the seat
    /// was already sealed for `Closing`, or `apply_quit` did not transition the
    /// Session into `Quit`).
    KeepSession,
    /// The seat was already sealed as `Quit` by another path.
    AlreadyQuitting,
    /// This caller won the atomic `Open -> Quit` transition and must drive
    /// `session_quit`.
    WonQuit,
}

/// Active `run.borrow()` relayed browsers sharing a borrowed [`Seat`] and
/// the seat's atomic close/quit seal state.
struct RelayedBrowsers {
    active: Vec<Arc<BorrowedBrowser>>,
    /// Most recently released live relayed browser, kept weak so a racing
    /// `session.close` between `release_relayed_browser` and
    /// `borrowed_browser.stop()` can still close Collie-opened targets if
    /// `place.at`'s driver was already lost.
    last_released: Option<Weak<BorrowedBrowser>>,
    seal: RelayedSeal,
}

struct SeatShared {
    pool: Pool,
    number: u64,
    placement: BrowserPlacement,
    /// How the browsers it is seated in show its pages.
    window: Window,
    /// Whether the browsers it is seated in launch with `standard` or
    /// `stealth` switches (#4621).
    mode: LaunchMode,
    /// The Session's one proxy and its egress relay, which it keeps in
    /// every browser (SA-22).
    egress: SessionEgress,
    /// The Session's device emulation and network throttling, kept across
    /// browser recycles (ADR 0083).
    emulation: SessionEmulation,
    /// The Borrowed browser it is seated in for good, outside the pool.
    borrowed: Option<Arc<BorrowedBrowser>>,
    /// Active `run.borrow()` relayed browsers sharing this Session's context
    /// so ending one borrow leaves sibling borrows alive (ADR 0056, D36),
    /// paired with [`RelayedSeal`] (`Open`, `Closing`, `Quit`) transitioned
    /// atomically with `SessionLife` when the Session closes or quits.
    relayed_browsers: SyncMutex<RelayedBrowsers>,
    /// Collie-opened page targets in a Borrowed browser context, shared across
    /// every `SessionDriver` this Seat creates so targets opened on an earlier
    /// relayed browser survive re-seating onto a sibling relay and still close
    /// via a live relayed browser when the Session ends (ADR 0056, #1329).
    borrowed_opened_targets: OpenedBorrowedTargets,
    /// The specific browser context ID when borrowing via `run.borrow()`,
    /// with whether it is the browser's default context.
    borrowed_context: Option<(String, bool)>,
    origins: Origins,
    /// The actor that alone holds its [`Place`] (STYLE.md: state with one
    /// owner is an actor): seating it, moving it out of a recycled browser,
    /// closing it and evacuating a closing browser each run whole, one at a
    /// time, draining queued evacuations deterministically ahead of commands.
    place: mpsc::Sender<PlaceCommand>,
    /// Keepalive sender for browser-close evacuation notifications; browsers
    /// hold weak handles ([`Evacuator`]) downgraded from this sender.
    evacuate: mpsc::Sender<(u64, oneshot::Sender<()>)>,
    /// Its Session's owner's starting side, on which its place actor and
    /// its pages' readers run, in its Run's span: its Session's end stops
    /// them (ADR 0146).
    tasks: TaskStarter,
}

/// The remaining `timeout.navigation` budget for opening a page as a whole
/// (ADR 0080, #2683): bounds making or moving the Session's browser context
/// (including recycle carry-over), creating and preparing the target, and
/// taking it into the Session, while excluding browser launch/connection
/// (`timeout.launch`, #2813).
#[derive(Clone)]
pub(crate) struct OpenBudget {
    deadline: Deadline,
    clock: Clock,
    spent: Duration,
}

impl OpenBudget {
    /// Starts a fresh budget for `deadline` on `clock`.
    pub(crate) fn new(deadline: Deadline, clock: Clock) -> Self {
        Self {
            deadline,
            clock,
            spent: Duration::ZERO,
        }
    }

    /// Runs `work` within the remaining budget, charging its elapsed time
    /// against `timeout.navigation`.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` naming `timeout.navigation` and
    /// `WaitedFor::BROWSER_ANSWER` once the non-launch opening time reaches
    /// the deadline.
    pub(crate) async fn within<T>(
        &mut self,
        work: impl Future<Output = T>,
    ) -> Result<T, CallError> {
        let limit = self.deadline.duration();
        let Some(left) = limit.checked_sub(self.spent).filter(|d| !d.is_zero()) else {
            return Err(self.deadline.exceeded(WaitedFor::BROWSER_ANSWER, limit));
        };
        let started = self.clock.now();
        let answer = tokio::select! {
            biased;
            answer = work => Ok(answer),
            () = self.clock.sleep_until(started + left) => {
                self.spent = limit;
                Err(self.deadline.exceeded(WaitedFor::BROWSER_ANSWER, limit))
            }
        }?;
        self.spent = self.spent.saturating_add(self.clock.now() - started);
        Ok(answer)
    }
}

/// Runs `work` under `budget` when one is active, or directly otherwise.
async fn within_budget<T>(
    budget: Option<&mut OpenBudget>,
    work: impl Future<Output = T>,
) -> Result<T, CallError> {
    let work = Box::pin(work);
    match budget {
        Some(budget) => budget.within(work).await,
        None => Ok(work.await),
    }
}

/// What a seat's place actor answers for [`PlaceCommand::Seated`].
type SeatedAnswer = Result<((u64, Driver, Opening), Option<OpenBudget>), CallError>;

/// What a seat's place actor is asked, each with where its answer goes.
enum PlaceCommand {
    /// Seat it where it is in no browser; for a page it `opens`, judge its
    /// browser, and move it first when [`rules::leaves`] says so. When
    /// `budget` is `Some`, non-launch seating work is bounded by it and
    /// cancelled immediately if the budget expires or the caller drops.
    Seated {
        opens: Option<Opens>,
        budget: Option<OpenBudget>,
        answer: oneshot::Sender<SeatedAnswer>,
    },
    /// Whether it is seated in the browser of this number now.
    IsIn(u64, oneshot::Sender<bool>),
    /// Take its browser contexts out of its place, for its closing.
    Close(oneshot::Sender<Contexts>),
}

/// A seat's browser contexts: the one it is seated in, and those it left
/// in recycled browsers.
type Contexts = (Option<(u64, Driver)>, Vec<(u64, Driver)>);

/// How many asks a seat's place actor holds unread before an asker waits.
const PLACE_COMMANDS: usize = 16;

/// The Session's driver in one browser.
type Driver = Arc<SessionDriver<Behind>>;

/// The number a Borrowed browser goes by, which no browser of the pool
/// takes: the pool counts nothing under it.
const BORROWED: u64 = 0;

#[derive(Default)]
struct Place {
    /// The browser it is seated in, by number, and its driver there.
    at: Option<(u64, Driver)>,
    /// Set once its Session closed it: it is never seated again (#697).
    closed: bool,
    /// The browser it was seated in, by number, once that browser quit or
    /// crashed and left the pool: the browser took its Session with it (S8,
    /// S9), so it is never seated in another, and it still counts as
    /// seated there for the loss to reach its Session.
    lost: Option<u64>,
    /// What it takes to the next browser it is seated in.
    carried: Carried,
    /// Its browser contexts in recycled browsers, which still hold pages it
    /// opened there.
    left: Vec<(u64, Driver)>,
}

/// The failure of an ask to a seat its Session closed.
fn place_closed() -> CallError {
    crate::errors::cancelled(
        goodfetch_protocol::connection::CancelledBy::Program,
        goodfetch_protocol::connection::ClosedValue::Session,
    )
}

/// Pool placement, window mode, and launch mode for a launched browser seat.
pub(crate) struct SeatPlacement {
    pub(crate) placement: BrowserPlacement,
    pub(crate) window: Window,
    pub(crate) mode: LaunchMode,
}

/// Placement, egress, and emulation configuration for [`Seat::of`].
struct SeatSpec {
    placement: BrowserPlacement,
    window: Window,
    mode: LaunchMode,
    egress: SessionEgress,
    emulation: SessionEmulation,
}

impl Seat {
    /// A seat for a Session whose requests leave through `egress`, its
    /// proxy and its egress relay, and whose pages run under `emulation` in
    /// every browser it is seated in, placed under `placement` on its first
    /// use, in browsers that show its pages as `window` says. Its place actor
    /// and its pages' readers are tasks of `tasks`, its Session's owner.
    pub(crate) fn new(
        pool: &Pool,
        placement: SeatPlacement,
        egress: SessionEgress,
        emulation: SessionEmulation,
        tasks: TaskStarter,
    ) -> Self {
        let SeatPlacement {
            placement,
            window,
            mode,
        } = placement;
        Self::of(
            pool,
            SeatSpec {
                placement,
                window,
                mode,
                egress,
                emulation,
            },
            None,
            Carried::default(),
            tasks,
        )
    }

    /// A seat for a Session reopened from run state, carrying `carried`
    /// cookies and `localStorage` into the first browser context it opens
    /// (ADRs 0092, 0102).
    pub(crate) fn with_carried(
        pool: &Pool,
        placement: SeatPlacement,
        egress: SessionEgress,
        emulation: SessionEmulation,
        carried: Carried,
        tasks: TaskStarter,
    ) -> Self {
        let SeatPlacement {
            placement,
            window,
            mode,
        } = placement;
        Self::of(
            pool,
            SeatSpec {
                placement,
                window,
                mode,
                egress,
                emulation,
            },
            None,
            carried,
            tasks,
        )
    }

    /// A seat for a Session on an engine-managed loopback CDP server (such
    /// as `lightpanda serve`, issue 1653): never enters Chromium's pool,
    /// creates its own browser context on that server, and closes its
    /// connection when the Run ends.
    pub(crate) fn local_cdp(pool: &Pool, ws_url: String, tasks: TaskStarter) -> Self {
        let browser = Arc::new(BorrowedBrowser::new_local(Arc::clone(pool.run()), ws_url));
        pool.register_borrowed(Arc::clone(&browser));
        Self::of(
            pool,
            SeatSpec {
                placement: BrowserPlacement::Shared,
                window: Window::Headless,
                mode: LaunchMode::Standard,
                egress: SessionEgress::default(),
                emulation: SessionEmulation::borrowed(),
            },
            Some(BorrowedSeat {
                browser,
                context: None,
            }),
            Carried::default(),
            tasks,
        )
    }

    /// A seat for a Session on the Borrowed browser at `cdp_url`, which
    /// never enters the pool: it is neither recycled, nor counted, nor
    /// closed (ADR 0056). Its tasks are `tasks`', as [`Seat::new`]'s.
    pub(crate) fn borrowed(
        pool: &Pool,
        cdp_url: CdpUrl,
        egress: SessionEgress,
        tasks: TaskStarter,
    ) -> Self {
        let browser = Arc::new(BorrowedBrowser::new(
            Arc::clone(pool.run()),
            BorrowedSource::CdpUrl(cdp_url),
        ));
        pool.register_borrowed(Arc::clone(&browser));
        // A Borrowed browser shows its pages as it was started: the window
        // is never asked for.
        Self::of(
            pool,
            SeatSpec {
                placement: BrowserPlacement::Shared,
                window: Window::Headless,
                mode: LaunchMode::Standard,
                egress,
                emulation: SessionEmulation::borrowed(),
            },
            Some(BorrowedSeat {
                browser,
                context: None,
            }),
            Carried::default(),
            tasks,
        )
    }

    /// A seat for a Session on a person's running browser (`running_browser`,
    /// ADR 0056; ticket #742): shares one consented connection per Run per
    /// user data directory, held for the Run's life, never closing the browser.
    pub(crate) fn running_browser(
        pool: &Pool,
        data_dir: std::path::PathBuf,
        cdp_url: CdpUrl,
        egress: SessionEgress,
        tasks: TaskStarter,
    ) -> Self {
        let browser = pool.get_or_register_running(data_dir, cdp_url);
        Self::of(
            pool,
            SeatSpec {
                placement: BrowserPlacement::Shared,
                window: Window::Headless,
                mode: LaunchMode::Standard,
                egress,
                emulation: SessionEmulation::borrowed(),
            },
            Some(BorrowedSeat {
                browser,
                context: None,
            }),
            Carried::default(),
            tasks,
        )
    }

    /// A seat for a Session on a `run.borrow()` relayed browser in a specific
    /// browser context (ADRs 0056 and 0089).
    pub(crate) fn relayed(
        pool: &Pool,
        browser: Arc<BorrowedBrowser>,
        borrowed_context: Option<(String, bool)>,
        egress: SessionEgress,
        tasks: TaskStarter,
    ) -> Self {
        pool.register_borrowed(Arc::clone(&browser));
        Self::of(
            pool,
            SeatSpec {
                placement: BrowserPlacement::Shared,
                window: Window::Headless,
                mode: LaunchMode::Standard,
                egress,
                emulation: SessionEmulation::borrowed(),
            },
            Some(BorrowedSeat {
                browser,
                context: borrowed_context,
            }),
            Carried::default(),
            tasks,
        )
    }

    fn of(
        pool: &Pool,
        spec: SeatSpec,
        borrowed: Option<BorrowedSeat>,
        carried: Carried,
        tasks: TaskStarter,
    ) -> Self {
        let SeatSpec {
            placement,
            window,
            mode,
            egress,
            emulation,
        } = spec;
        let number = pool.allocate_seat();
        let origins = Origins::default();
        origins.seed(carried.origins());
        let (place, commands) = mpsc::channel(PLACE_COMMANDS);
        let (evacuate, evacuations) = mpsc::channel(PLACE_COMMANDS);
        let (borrowed_browser, borrowed_context) = match borrowed {
            Some(BorrowedSeat { browser, context }) => (Some(browser), context),
            None => (None, None),
        };
        let shared = Arc::new(SeatShared {
            pool: pool.clone(),
            number,
            placement,
            window,
            mode,
            egress,
            emulation,
            borrowed: borrowed_browser.clone(),
            relayed_browsers: SyncMutex::new(RelayedBrowsers {
                active: borrowed_browser.into_iter().collect(),
                last_released: None,
                seal: RelayedSeal::Open,
            }),
            borrowed_opened_targets: OpenedBorrowedTargets::default(),
            borrowed_context,
            origins,
            place,
            evacuate,
            tasks,
        });
        let ended = shared.tasks.child_token();
        shared.spawn(keep_place(
            Arc::downgrade(&shared),
            commands,
            evacuations,
            carried,
            ended,
        ));
        Self { shared }
    }

    /// Makes the Session's browser context, launching a browser first when
    /// none of the Run has room: a missing build or a browser that does
    /// not start raises its code here.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer: the seating goes on.
    pub(crate) async fn open(&self) -> Result<(), CallError> {
        self.shared.seated(None).await.map(drop)
    }

    /// Opens a page of the Session in its browser, of `visibility`,
    /// unless that one is recycled, in which case the Session moves first.
    /// Non-launch seating work and target creation/preparation share `budget`.
    pub(crate) async fn new_page(
        &self,
        visibility: Visibility,
        budget: &mut OpenBudget,
    ) -> Result<(PageDriver, InBrowser), CallError> {
        self.page_seated(Opens::ProgramPage, visibility, budget)
            .await
    }

    /// Opens a page the engine drives itself, which counts toward its
    /// browser's limits and moves the Session off a recycled browser as a
    /// program's page does, unless that `races` a program's navigation: a
    /// move then would take the Session's storage before that navigation's
    /// document wrote it, so the page opens beside it, in a browser that is
    /// not closing, and the Session's next page moves it. Hidden, so Chromium
    /// asks no site for the icon of the document it loads (ticket #1608).
    /// Non-launch seating work and target creation/preparation share `budget`.
    pub(crate) async fn new_engine_page(
        &self,
        races: bool,
        budget: &mut OpenBudget,
    ) -> Result<(PageDriver, InBrowser), CallError> {
        self.page_seated(Opens::EnginePage { races }, Visibility::Hidden, budget)
            .await
    }

    /// Opens the page `opens`, of `visibility`, where the Session is seated,
    /// having first left its browser when [`rules::leaves`] says so.
    async fn page_seated(
        &self,
        opens: Opens,
        visibility: Visibility,
        budget: &mut OpenBudget,
    ) -> Result<(PageDriver, InBrowser), CallError> {
        let (number, driver, opening) = self.shared.seated_for_page(opens, budget).await?;
        let in_browser = InBrowser::begin(self.shared.pool.clone(), number, self.shared.number);
        drop(opening);
        let page = match opens {
            Opens::ProgramPage => {
                budget
                    .within(Box::pin(driver.new_page(visibility)))
                    .await??
            }
            Opens::EnginePage { .. } => budget.within(Box::pin(driver.new_engine_page())).await??,
        };
        self.shared.read(&page);
        Ok((page, in_browser))
    }

    /// Releases any held cloud-browser provider Politeness Permit synchronously
    /// when a `cdp_url` Session ends, waking waiting Runs immediately.
    pub(crate) async fn release_provider_permit(&self) {
        if let Some(browser) = &self.shared.borrowed {
            browser.release_provider_permit().await;
        }
    }

    /// Canonical key of the single browser instance reached by this Seat's
    /// `cdp_url` connection, when its WebSocket path targets `/devtools/browser/<id>`.
    pub(crate) fn reached_browser_key(&self) -> Option<&str> {
        self.shared
            .borrowed
            .as_ref()
            .and_then(|browser| browser.reached_browser_key())
    }

    /// Whether this Seat is backed by a Borrowed browser.
    pub(crate) fn is_borrowed(&self) -> bool {
        self.shared.borrowed.is_some()
    }

    /// Whether all of this Seat's Borrowed browsers have stopped or lost their
    /// connection, or the seat has already been sealed for close/quit.
    pub(crate) fn is_borrowed_stopped(&self) -> bool {
        self.shared.borrowed.is_some() && {
            let relayed = lock(&self.shared.relayed_browsers);
            relayed.seal != RelayedSeal::Open
                || relayed.active.iter().all(|browser| browser.is_lost())
        }
    }

    /// Unconditionally seals this Seat's relayed-browser list as `Closing` (if
    /// still `Open`) so no concurrent `open_relayed_session` can join a
    /// closing, closed, crashed, or panicked Session via
    /// [`Self::try_add_relayed_browser`].
    pub(crate) fn seal_relayed(&self) {
        if self.shared.borrowed.is_none() {
            return;
        }
        let mut relayed = lock(&self.shared.relayed_browsers);
        if relayed.seal == RelayedSeal::Open {
            relayed.seal = RelayedSeal::Closing;
        }
    }

    /// Atomically executes `apply` (which must only take leaf locks such as
    /// `SessionLife`, preserving the `relayed_browsers -> SessionLife` lock
    /// order) and transitions `RelayedSeal::Open -> RelayedSeal::Closing`
    /// under one `relayed_browsers` lock so no concurrent
    /// [`Self::try_add_relayed_browser`] or `BrowserQuit` can observe a
    /// non-serving `SessionLife` alongside an unsealed seat (#1329).
    pub(crate) fn seal_relayed_with<T>(&self, apply: impl FnOnce() -> T) -> T {
        if self.shared.borrowed.is_none() {
            return apply();
        }
        let mut relayed = lock(&self.shared.relayed_browsers);
        let result = apply();
        if relayed.seal == RelayedSeal::Open {
            relayed.seal = RelayedSeal::Closing;
        }
        result
    }

    /// Unconditionally seals this Seat's relayed-browser list as `Closing` (if
    /// still `Open`) from `Drop` without panicking on an interrupted lock
    /// (ADR 0148).
    pub(crate) fn seal_relayed_on_drop(&self) {
        if self.shared.borrowed.is_none() {
            return;
        }
        if let Some(mut relayed) = self.shared.relayed_browsers.lock_on_drop()
            && relayed.seal == RelayedSeal::Open
        {
            relayed.seal = RelayedSeal::Closing;
        }
    }

    /// Atomically removes `browser` (recording `last_released` when removed
    /// while still live), checks whether the Seat is sealed for `Closing` or
    /// has no live active sibling remaining, seals `Open -> Closing`, and runs
    /// `apply_close` under the `relayed_browsers` lock so a late `BrowserQuit`
    /// can never steal teardown between release, seal, and `SessionLife::apply`
    /// (#1329).
    pub(crate) fn release_and_try_seal_for_close<T>(
        &self,
        browser: Option<&Arc<BorrowedBrowser>>,
        apply_close: impl FnOnce() -> T,
    ) -> Option<T> {
        self.shared.borrowed.as_ref()?;
        let mut relayed = lock(&self.shared.relayed_browsers);
        if let Some(browser) = browser {
            let before = relayed.active.len();
            relayed.active.retain(|b| !Arc::ptr_eq(b, browser));
            if relayed.active.len() < before && !browser.is_lost() {
                relayed.last_released = Some(Arc::downgrade(browser));
            }
        }
        match relayed.seal {
            RelayedSeal::Quit => None,
            RelayedSeal::Closing => Some(apply_close()),
            RelayedSeal::Open => {
                if relayed.active.iter().any(|existing| !existing.is_lost()) {
                    None
                } else {
                    relayed.seal = RelayedSeal::Closing;
                    Some(apply_close())
                }
            }
        }
    }

    /// Atomically removes `browser`, checks whether the Seat is already
    /// `Closing` (`KeepSession`), already `Quit` (`AlreadyQuitting`), or still
    /// `Open` with a live active sibling (`KeepSession`); when `Open` and all
    /// active relayed browsers are lost, executes `apply_quit` under the
    /// `relayed_browsers` lock, sealing `Quit` + returning `WonQuit` iff it
    /// returns `true`, otherwise sealing `Closing` + returning `KeepSession`
    /// (#1329).
    pub(crate) fn release_and_try_seal_for_quit(
        &self,
        browser: Option<&Arc<BorrowedBrowser>>,
        apply_quit: impl FnOnce() -> bool,
    ) -> BorrowedQuitDecision {
        if self.shared.borrowed.is_none() {
            return BorrowedQuitDecision::KeepSession;
        }
        let mut relayed = lock(&self.shared.relayed_browsers);
        if let Some(browser) = browser {
            let before = relayed.active.len();
            relayed.active.retain(|b| !Arc::ptr_eq(b, browser));
            if relayed.active.len() < before && !browser.is_lost() {
                relayed.last_released = Some(Arc::downgrade(browser));
            }
        }
        match relayed.seal {
            RelayedSeal::Closing => BorrowedQuitDecision::KeepSession,
            RelayedSeal::Quit => BorrowedQuitDecision::AlreadyQuitting,
            RelayedSeal::Open => {
                if relayed.active.iter().any(|existing| !existing.is_lost()) {
                    BorrowedQuitDecision::KeepSession
                } else if apply_quit() {
                    relayed.seal = RelayedSeal::Quit;
                    BorrowedQuitDecision::WonQuit
                } else {
                    relayed.seal = RelayedSeal::Closing;
                    BorrowedQuitDecision::KeepSession
                }
            }
        }
    }

    /// Atomically checks under one `relayed_browsers` lock that this Seat is
    /// still `RelayedSeal::Open`, has a live active relay, and `still_serving()`
    /// holds (strict `relayed_browsers -> SessionLife` lock order) before
    /// pushing `browser` into `relayed_browsers.active` — never inserting a
    /// speculative entry a racing cancel/quit could observe — and then
    /// registers pool loss-following outside the lock (#1329).
    pub(crate) fn try_add_relayed_browser(
        &self,
        browser: &Arc<BorrowedBrowser>,
        still_serving: impl FnOnce() -> bool,
    ) -> bool {
        {
            let mut relayed = lock(&self.shared.relayed_browsers);
            if relayed.seal != RelayedSeal::Open
                || relayed.active.iter().all(|existing| existing.is_lost())
                || !still_serving()
            {
                return false;
            }
            relayed.active.push(Arc::clone(browser));
        }
        self.shared.pool.register_borrowed(Arc::clone(browser));
        if browser.is_connected() {
            self.shared
                .pool
                .follow_borrowed(self.shared.number, Arc::clone(browser));
        }
        true
    }

    /// Unregisters a `run.borrow()` relayed browser when that borrow call ends.
    pub(crate) fn release_relayed_browser(&self, browser: &Arc<BorrowedBrowser>) {
        let mut relayed = lock(&self.shared.relayed_browsers);
        let before = relayed.active.len();
        relayed.active.retain(|b| !Arc::ptr_eq(b, browser));
        if relayed.active.len() < before && !browser.is_lost() {
            relayed.last_released = Some(Arc::downgrade(browser));
        }
    }

    /// Unregisters a `run.borrow()` relayed browser from `Drop` using
    /// `lock_on_drop` so unwinding past an interrupted lock never aborts
    /// (ADR 0148).
    pub(crate) fn release_relayed_browser_on_drop(&self, browser: &Arc<BorrowedBrowser>) {
        if let Some(mut relayed) = self.shared.relayed_browsers.lock_on_drop() {
            relayed.active.retain(|b| !Arc::ptr_eq(b, browser));
        }
    }

    /// Attaches to an existing page target on a specific `run.borrow()` relayed
    /// browser without creating or owning the tab (`run.borrow(page)`).
    pub(crate) async fn attach_existing_page_on(
        &self,
        browser: Arc<BorrowedBrowser>,
        target_id: String,
    ) -> Result<(PageDriver, InBrowser), CallError> {
        let driver = SessionDriver::new(
            Behind::Borrowed(browser),
            SessionEgress::default(),
            SessionEmulation::borrowed(),
            self.shared.borrowed_context.clone(),
        );
        driver.open().await?;
        let in_browser = InBrowser::begin(self.shared.pool.clone(), BORROWED, self.shared.number);
        let page = driver.attach_existing_page(target_id).await?;
        self.shared.read(&page);
        Ok((page, in_browser))
    }

    /// Takes in a popup, `popup`, that a page of the Session opened in the
    /// browser `number`, its opener's: it counts there as a page the
    /// Session opened, and its documents' origins are carried as theirs.
    pub(crate) fn popup_in(&self, number: u64, popup: &PageDriver) -> InBrowser {
        let in_browser = InBrowser::begin(self.shared.pool.clone(), number, self.shared.number);
        self.shared.read(popup);
        in_browser
    }

    /// Whether the Session is seated where the browser lost at `at` was:
    /// in the pool's browser of that number, or the Borrowed browser of its
    /// own seat.
    pub(crate) async fn was_at(&self, at: &LostAt) -> bool {
        match *at {
            LostAt::Browser(number) => self.is_in(number).await,
            LostAt::Borrowed { seat } => self.shared.number == seat,
        }
    }

    /// The count in Usage of the crash of the browser `number`, where a
    /// page of the Session was: once per browser (ADR 0040), made by the
    /// first to take the crash and waited on by every other.
    pub(crate) fn crash_count_of(&self, number: u64) -> Arc<OnceCell<()>> {
        self.shared.pool.crash_count(number)
    }

    /// Whether the Session is seated in the browser `number` now, or was
    /// when that browser was lost.
    pub(crate) async fn is_in(&self, number: u64) -> bool {
        let (answer, answered) = oneshot::channel();
        if self
            .shared
            .place
            .send(PlaceCommand::IsIn(number, answer))
            .await
            .is_err()
        {
            return false;
        }
        answered.await.unwrap_or(false)
    }

    /// Re-applies this Session's shared browser-context settings (permissions)
    /// after a Lent page's attach ends (ADR 0089; #4786). When `page` is
    /// absent (for example after the lent target closed), restores directly
    /// against the seated browser context.
    pub(crate) async fn reapply_shared_after_attach(
        &self,
        page: Option<&PageDriver>,
    ) -> Result<(), CallError> {
        if let Some(page) = page {
            return page
                .reapply_shared_after_attach(&self.shared.emulation)
                .await;
        }
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver.reapply_shared_after_attach().await
    }

    /// Re-applies this Session's Page-local emulation and identity overrides
    /// to `page` after a Lent page's attach ends (ADR 0089; #4786).
    pub(crate) async fn reapply_page_local_after_attach(
        &self,
        page: &PageDriver,
    ) -> Result<(), CallError> {
        page.reapply_page_local_after_attach(&self.shared.emulation)
            .await
    }

    /// Captures the Session's current cookies and `localStorage` from its
    /// browser context when seated, returning `Ok(None)` if no browser context
    /// exists yet and `Ok(Some(carried))` (including empty state after deleting
    /// the last cookie) once seated (ADR 0035, ADR 0092; #736, #4784).
    pub(crate) async fn capture_carried_if_seated(&self) -> Result<Option<Carried>, CallError> {
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver.capture_if_seated(&self.shared.origins).await
    }

    /// Reads the live `localStorage` of a single departed `origin` in the
    /// Session's browser context (#4784).
    pub(crate) async fn capture_origin_local_storage(
        &self,
        origin: &str,
    ) -> Result<Option<Vec<(String, String)>>, CallError> {
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver.capture_origin_local_storage(origin).await
    }

    /// Reads the Session's cookies from its browser context (ADR 0092; #746).
    pub(crate) async fn get_cookies(
        &self,
    ) -> Result<Vec<goodfetch_protocol::page::storage::Cookie>, CallError> {
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver.cookies(CookieOp::Get).await
    }

    /// Adds cookies to the Session's browser context (ADR 0092; #746).
    pub(crate) async fn add_cookies(
        &self,
        cookies: Vec<goodfetch_protocol::page::storage::NewCookie>,
    ) -> Result<(), CallError> {
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver.cookies(CookieOp::Add(cookies)).await.map(drop)
    }

    /// Restores a [`Carried`] snapshot (cookies, storage, `IndexedDB`, OPFS,
    /// virtual authenticators) into the Session's live browser context
    /// (ADR 0006; ticket #747 Step 2 re-import).
    pub(crate) async fn restore_carried(&self, carried: &Carried) -> Result<(), CallError> {
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver.restore(carried).await?;
        self.shared.origins.seed(carried.origins());
        Ok(())
    }

    /// Clears cookies from the Session's browser context (ADR 0092; #746).
    pub(crate) async fn clear_cookies<F>(
        &self,
        clear_all: bool,
        should_delete: F,
    ) -> Result<(), CallError>
    where
        F: Fn(&goodfetch_protocol::page::storage::Cookie) -> bool + Sync,
    {
        let (_number, driver, _opening) = self.shared.seated(None).await?;
        driver
            .cookies(CookieOp::Clear {
                clear_all,
                should_delete: &should_delete,
            })
            .await
            .map(drop)
    }

    /// Closes the Session's browser contexts, and with them every page in
    /// them; its browsers stay, for the Run's other Sessions.
    pub(crate) async fn close(&self) {
        self.close_with_borrowed(None, None).await;
    }

    /// Closes the Session's browser contexts. For true Borrowed seats
    /// (excluding engine-managed `local_cdp` Lightpanda), drains Collie-opened
    /// borrowed targets within one shared [`BorrowedCloseBudget`] over a
    /// deduplicated candidate list in strict order:
    /// 1. all live `relayed.active` siblings,
    /// 2. caller's healthy `fallback` (never excluded even when `fallback == place_at`),
    /// 3. `place_at`'s borrowed browser,
    /// 4. upgraded `relayed.last_released`,
    ///
    /// then forgets local borrowed context tracking synchronously without ever
    /// re-entering `driver.close().await` on an unresponsive `place.at` (#1329).
    pub(crate) async fn close_with_borrowed(
        &self,
        fallback: Option<&Arc<BorrowedBrowser>>,
        budget: Option<BorrowedCloseBudget>,
    ) {
        let (answer, answered) = oneshot::channel();
        if self
            .shared
            .place
            .send(PlaceCommand::Close(answer))
            .await
            .is_err()
        {
            return;
        }
        // Its contexts are taken out of its place by its actor, and close
        // here, outside it.
        let Ok((at, left)) = answered.await else {
            return;
        };
        if self
            .shared
            .borrowed
            .as_ref()
            .is_some_and(|browser| browser.is_borrowed())
        {
            let clock = self.shared.pool.run().identity.clock();
            let budget = budget
                .unwrap_or_else(|| BorrowedCloseBudget::from_run(&self.shared.pool.run().identity));
            let place_at = at
                .as_ref()
                .and_then(|(_, driver)| driver.borrowed_browser().cloned());
            let candidates = self.borrowed_close_candidates(fallback, place_at.as_ref());
            for candidate in candidates {
                if self.shared.borrowed_opened_targets.is_empty() || budget.is_exhausted(&clock) {
                    break;
                }
                if candidate.is_lost() {
                    continue;
                }
                candidate
                    .close_opened_targets(&self.shared.borrowed_opened_targets, &budget)
                    .await;
            }
            if let Some((number, driver)) = at {
                driver.forget_borrowed_context();
                self.shared.pool.leave(number, self.shared.number);
            }
            for (_, driver) in left {
                driver.forget_borrowed_context();
            }
            return;
        }
        if let Some((number, driver)) = at {
            driver.close().await;
            self.shared.pool.leave(number, self.shared.number);
        }
        for (_, driver) in left {
            driver.close().await;
        }
    }

    fn borrowed_close_candidates(
        &self,
        fallback: Option<&Arc<BorrowedBrowser>>,
        place_at: Option<&Arc<BorrowedBrowser>>,
    ) -> Vec<Arc<BorrowedBrowser>> {
        let mut candidates: Vec<Arc<BorrowedBrowser>> = Vec::new();
        let mut push_unique = |browser: &Arc<BorrowedBrowser>| {
            if !browser.is_lost() && !candidates.iter().any(|seen| Arc::ptr_eq(seen, browser)) {
                candidates.push(Arc::clone(browser));
            }
        };
        let (active, last_released) = {
            let relayed = lock(&self.shared.relayed_browsers);
            (
                relayed.active.clone(),
                relayed.last_released.as_ref().and_then(Weak::upgrade),
            )
        };
        for browser in &active {
            push_unique(browser);
        }
        if let Some(browser) = fallback {
            push_unique(browser);
        }
        if let Some(browser) = place_at {
            push_unique(browser);
        }
        if let Some(browser) = &last_released {
            push_unique(browser);
        }
        candidates
    }
}

#[cfg(test)]
impl Seat {
    /// The pool's browser `number`, while the pool holds it.
    pub(crate) fn browser(&self, number: u64) -> Option<Arc<LocalBrowser>> {
        self.shared.pool.browser(number)
    }

    /// This Seat's unique seat number (`LostAt::Borrowed { seat }`).
    pub(crate) fn number(&self) -> u64 {
        self.shared.number
    }
}

/// Cleans up a launched browser placement if seating or leaving fails or is
/// cancelled (e.g. on page-open timeout or caller drop): removes the seat
/// from the browser's `seated` set and disposes its browser context if one
/// was already created.
struct SeatingGuard {
    pool: Pool,
    number: u64,
    seat: u64,
    driver: Option<Driver>,
    tasks: TaskStarter,
}

impl SeatingGuard {
    fn arm(pool: Pool, number: u64, seat: u64, driver: Driver, tasks: TaskStarter) -> Self {
        Self {
            pool,
            number,
            seat,
            driver: Some(driver),
            tasks,
        }
    }

    fn disarm(&mut self) {
        self.driver = None;
    }
}

impl Drop for SeatingGuard {
    fn drop(&mut self) {
        let Some(driver) = self.driver.take() else {
            return;
        };
        self.pool.leave_on_drop(self.number, self.seat);
        if driver.has_context() {
            self.tasks.spawn(async move {
                driver.close().await;
            });
        }
    }
}

impl SeatShared {
    /// Asks its place actor for the browser it is seated in, as
    /// [`PlaceCommand::Seated`] says.
    async fn seated(&self, opens: Option<Opens>) -> Result<(u64, Driver, Opening), CallError> {
        let (answer, answered) = oneshot::channel();
        self.place
            .send(PlaceCommand::Seated {
                opens,
                budget: None,
                answer,
            })
            .await
            .map_err(|_| self.place_ended())?;
        let (seated, _) = answered.await.map_err(|_| self.place_ended())??;
        Ok(seated)
    }

    /// As [`Self::seated`], for opening a page under `budget`: non-launch
    /// seating work spends `budget`, and `keep_place` cancels the work if
    /// `budget` expires or this future is dropped.
    async fn seated_for_page(
        &self,
        opens: Opens,
        budget: &mut OpenBudget,
    ) -> Result<(u64, Driver, Opening), CallError> {
        let (answer, answered) = oneshot::channel();
        self.place
            .send(PlaceCommand::Seated {
                opens: Some(opens),
                budget: Some(budget.clone()),
                answer,
            })
            .await
            .map_err(|_| self.place_ended())?;
        let (seated, returned_budget) = answered.await.map_err(|_| self.place_ended())??;
        if let Some(returned) = returned_budget {
            *budget = returned;
        }
        Ok(seated)
    }

    /// The failure of an ask its place actor never answered: the actor
    /// ends with its Session, as its close does, or with its Run, whose
    /// stop the ask then fails as.
    fn place_ended(&self) -> CallError {
        if self.pool.run().identity.owner().is_cancelled() {
            crate::errors::run_stopped(&self.pool.run().identity)
        } else {
            place_closed()
        }
    }

    /// Starts `task` on its Session's owner, in its Run's span.
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let span = self.pool.run().identity.span().clone();
        self.tasks.spawn(task.instrument(span));
    }

    /// Reads the events of `page`, one of its Session's pages, taking its
    /// documents' origins as its own, until they end or its Session ends.
    fn read(&self, page: &PageDriver) {
        let (reading, ended) = (page.reading(Some(&self.origins)), self.tasks.child_token());
        self.spawn(async move {
            tokio::select! {
                () = reading => {}
                () = ended.cancelled() => {}
            }
        });
    }
}

/// The place actor of the seat `seat`: it alone holds the seat's
/// [`Place`], and answers `commands` and `evacuations` one at a time until
/// the seat is dropped or `ended` is cancelled, as its Session's owner is at
/// its end or its Run's.
async fn keep_place(
    seat: Weak<SeatShared>,
    mut commands: mpsc::Receiver<PlaceCommand>,
    mut evacuations: mpsc::Receiver<(u64, oneshot::Sender<()>)>,
    carried: Carried,
    ended: CancellationToken,
) {
    enum Input {
        Command(PlaceCommand),
        Evacuate(u64, oneshot::Sender<()>),
    }
    let mut place = Place {
        carried,
        ..Place::default()
    };
    loop {
        let input = tokio::select! {
            biased;
            () = ended.cancelled() => None,
            evacuation = evacuations.recv() => evacuation.map(|(n, a)| Input::Evacuate(n, a)),
            command = commands.recv() => command.map(Input::Command),
        };
        let Some(input) = input else {
            break;
        };
        let Some(seat) = seat.upgrade() else {
            break;
        };
        match input {
            // A seat its Session closed opens no browser context again,
            // whatever asked before the close and arrives after it.
            Input::Command(PlaceCommand::Seated { answer, .. }) if place.closed => {
                let _ = answer.send(Err(place_closed()));
            }
            // Its Session settles the failure into the loss once it reaches
            // it (`SessionLife::settled`).
            Input::Command(PlaceCommand::Seated { answer, .. }) if place.lost.is_some() => {
                let _ = answer.send(Err(crate::errors::browser_crashed(None)));
            }
            Input::Command(PlaceCommand::Seated {
                opens,
                budget,
                mut answer,
            }) => {
                if let Some(mut budget) = budget {
                    let seated = tokio::select! {
                        biased;
                        () = answer.closed() => None,
                        seated = seat.seated_moving(&mut place, opens, Some(&mut budget)) => {
                            Some(seated.map(|seated| (seated, Some(budget))))
                        }
                    };
                    if let Some(seated) = seated {
                        let _ = answer.send(seated);
                    }
                } else {
                    let seated = seat.seated_moving(&mut place, opens, None).await;
                    // An asker that left drops what it asked for.
                    let _ = answer.send(seated.map(|seated| (seated, None)));
                }
            }
            Input::Command(PlaceCommand::IsIn(number, answer)) => {
                let seated = place.at.as_ref().is_some_and(|(at, _)| *at == number);
                let _ = answer.send(seated || place.lost == Some(number));
            }
            Input::Command(PlaceCommand::Close(answer)) => {
                place.closed = true;
                place.carried = Carried::default();
                let _ = answer.send((place.at.take(), std::mem::take(&mut place.left)));
            }
            Input::Evacuate(number, answer) => {
                place.left.retain(|(left, _)| *left != number);
                let (here, lost) = place.at.as_ref().map_or((false, false), |(at, driver)| {
                    (*at == number, *at == number && driver.browser_lost())
                });
                if lost {
                    // A lost browser hands nothing over: nothing is left
                    // to capture, and its Session went with it.
                    place.at = None;
                    place.lost = Some(number);
                    place.carried = Carried::default();
                    seat.pool.leave(number, seat.number);
                } else if here {
                    let _ = seat.leave(&mut place, None).await;
                }
                let _ = answer.send(());
            }
        }
    }
}

impl SeatShared {
    /// The browser the Session is seated in and its driver there, seating
    /// it as [`Self::seated_in`] does; for a page it `opens`, each browser of
    /// the pool it is seated in is judged, and it leaves one as often as
    /// [`rules::leaves`] says so. A Session seated in a browser that quit or
    /// crashed never leaves it: the browser took the Session with it (S8,
    /// S9), so the call raises `page_crashed`, which its caller settles into
    /// the Session's end once the loss reaches it.
    async fn seated_moving(
        self: &Arc<Self>,
        place: &mut Place,
        opens: Option<Opens>,
        mut budget: Option<&mut OpenBudget>,
    ) -> Result<(u64, Driver, Opening), CallError> {
        loop {
            let (number, driver, opening) = self.seated_in(place, budget.as_deref_mut()).await?;
            if driver.browser_lost() {
                return Err(crate::errors::browser_crashed(None));
            }
            let Some(opens) = opens.filter(|_| self.borrowed.is_none()) else {
                return Ok((number, driver, opening));
            };
            if !rules::leaves(opens, self.pool.judged(number)) {
                return Ok((number, driver, opening));
            }
            drop(opening);
            self.leave(place, budget.as_deref_mut()).await?;
        }
    }

    /// Seats (or re-seats) this borrowed Seat on `borrowed`, sharing
    /// [`Self::borrowed_opened_targets`] so Collie-opened targets survive
    /// re-seating across sibling relays.
    async fn seat_borrowed(
        &self,
        place: &mut Place,
        borrowed: Arc<BorrowedBrowser>,
        budget: Option<&mut OpenBudget>,
    ) -> Result<(u64, Driver, Opening), CallError> {
        let driver = Arc::new(
            SessionDriver::new(
                Behind::Borrowed(Arc::clone(&borrowed)),
                SessionEgress::default(),
                SessionEmulation::borrowed(),
                self.borrowed_context.clone(),
            )
            .with_opened_targets(self.borrowed_opened_targets.clone()),
        );
        let connected = driver.connect().await?;
        within_budget(budget, driver.open_context(&connected)).await??;
        place.at = Some((BORROWED, Arc::clone(&driver)));
        self.pool.follow_borrowed(self.number, borrowed);
        Ok((
            BORROWED,
            driver,
            Opening::begin(self.pool.clone(), BORROWED),
        ))
    }

    /// The browser the Session is seated in and its driver there, seating
    /// it with what it carries when it is in none; the browser is not idle
    /// while the [`Opening`] lives. Bringing up the browser itself stays
    /// under `timeout.launch` (#2813) and does not spend `budget`.
    async fn seated_in(
        self: &Arc<Self>,
        place: &mut Place,
        budget: Option<&mut OpenBudget>,
    ) -> Result<(u64, Driver, Opening), CallError> {
        if let Some((number, driver)) = &place.at {
            if !driver.browser_lost() {
                return Ok((
                    *number,
                    Arc::clone(driver),
                    Opening::begin(self.pool.clone(), *number),
                ));
            }
            // If a relayed borrow ended while a sibling borrow is still active
            // in the same context, re-seat on a live sibling relayed browser.
            let live_sibling = lock(&self.relayed_browsers)
                .active
                .iter()
                .find(|b| !b.is_lost())
                .cloned();
            if let Some(borrowed) = live_sibling {
                return self.seat_borrowed(place, borrowed, budget).await;
            }
            return Ok((
                *number,
                Arc::clone(driver),
                Opening::begin(self.pool.clone(), *number),
            ));
        }
        if let Some(borrowed) = &self.borrowed {
            let active = lock(&self.relayed_browsers)
                .active
                .iter()
                .find(|b| !b.is_lost())
                .cloned()
                .unwrap_or_else(|| Arc::clone(borrowed));
            return self.seat_borrowed(place, active, budget).await;
        }
        let evacuator = Evacuator {
            tx: self.evacuate.downgrade(),
        };
        let (number, browser, opening) = self.pool.place(
            self.number,
            &self.placement,
            (self.window, self.mode),
            evacuator,
        );
        let driver = Arc::new(SessionDriver::new(
            Behind::Launched(browser),
            self.egress.clone(),
            self.emulation.clone(),
            None,
        ));
        let mut seating = SeatingGuard::arm(
            self.pool.clone(),
            number,
            self.number,
            Arc::clone(&driver),
            self.tasks.clone(),
        );
        // Browser launch/bring-up stays under `timeout.launch` (ADR 0080,
        // #2813) and does not spend `timeout.navigation`.
        let connected = driver.connect().await?;
        let carried = &place.carried;
        within_budget(budget, async {
            driver.open_context(&connected).await?;
            driver.restore(carried).await
        })
        .await??;
        seating.disarm();
        place.carried = Carried::default();
        place.at = Some((number, Arc::clone(&driver)));
        self.pool.govern(number);
        self.pool.follow(number);
        Ok((number, driver, opening))
    }

    /// The Session leaves its browser, recycled, taking its cookies and
    /// storage along; its context stays while it holds pages it opened
    /// there.
    async fn leave(
        &self,
        place: &mut Place,
        mut budget: Option<&mut OpenBudget>,
    ) -> Result<(), CallError> {
        let Some((number, driver)) = place.at.as_ref().map(|(n, d)| (*n, Arc::clone(d))) else {
            return Ok(());
        };
        // Capture while `place.at` is still intact so expiry or cancellation
        // during capture leaves the seat consistent.
        let carried =
            match within_budget(budget.as_deref_mut(), driver.capture(&self.origins)).await? {
                Ok(carried) => carried,
                Err(error) => {
                    tracing::warn!(%error, "a Session's cookies and storage are not carried over");
                    Carried::default()
                }
            };
        place.at = None;
        place.carried = carried;
        if self.pool.has_pages(number, self.number) {
            place.left.push((number, driver));
            self.pool.leave(number, self.number);
            return Ok(());
        }
        let mut leaving = SeatingGuard::arm(
            self.pool.clone(),
            number,
            self.number,
            Arc::clone(&driver),
            self.tasks.clone(),
        );
        within_budget(budget, driver.close()).await?;
        leaving.disarm();
        self.pool.leave(number, self.number);
        Ok(())
    }
}

/// The egress relay's certificate authority of `run`, made in memory now,
/// constrained to the domains its `tls.accept_invalid_certs`,
/// `tls.trusted_cas` and `tls.client_certificates` list, its key's
/// hash and its domains recorded in the Run's Provenance: none when it
/// lists none. A Run whose authority cannot be made has none: its
/// listed hosts are tunnelled, and the browser refuses their certificates.
fn authority_of(run: &BrowserRun, exceptions: &CertificateExceptions) -> Option<Arc<Authority>> {
    let mut domains = exceptions.domains();
    for setting in [&TLS_TRUSTED_CAS, &TLS_CLIENT_CERTIFICATES] {
        let listed = run
            .identity
            .settings()
            .map(|settings| settings.resolved().value(setting))
            .and_then(serde_json::Value::as_object);
        for domain in listed.into_iter().flat_map(serde_json::Map::keys) {
            let Some(domain) = host_name::key(domain) else {
                continue;
            };
            if !domains.contains(&domain) {
                domains.push(domain);
            }
        }
    }
    if domains.is_empty() {
        return None;
    }
    match Authority::new(domains.clone()) {
        Ok(authority) => {
            // Its key's hash alone is recorded: neither its key nor its
            // certificate is written anywhere.
            let entry = serde_json::json!({
                "action": "relay_authority",
                "spki_sha256": authority.spki_sha256(),
                "domains": domains,
            });
            let recorded = run.trace.clone();
            run.identity
                .spawn(async move { crate::trace::provenance(&recorded, entry).await });
            Some(Arc::new(authority))
        }
        Err(error) => {
            tracing::warn!(%error, "the egress relay has no certificate authority, so no host is terminated");
            None
        }
    }
}

/// The invalid-certificate exceptions of `run`'s `tls.accept_invalid_certs`,
/// pinning in the person's known-certificates store; none, logged, when an
/// entry names no host.
fn exceptions_of(run: &BrowserRun) -> CertificateExceptions {
    let setting = run
        .identity
        .settings()
        .map(|settings| settings.resolved().value(&TLS_ACCEPT_INVALID_CERTS).clone())
        .unwrap_or_default();
    let book = PinBook {
        store: run.engine.known_certificates().clone(),
        person: CALLER.to_owned(),
        run_id: Some(run.identity.id().clone()),
        audit: Arc::new(run.engine.audit().clone()),
        clock: run.identity.clock(),
    };
    CertificateExceptions::listed(&setting, book, run.keys.secrets().exception_hosts())
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "`tls.accept_invalid_certs` names no host, so it makes no exception");
            CertificateExceptions::default()
        })
}

/// The client certificates of `run`'s `tls.client_certificates`, whose
/// private keys are resolved only when a handshake with a listed host opens
/// (ADR 0042).
fn client_certificates_of(run: &BrowserRun) -> ClientCertificates {
    let Some(settings) = run.identity.settings() else {
        return ClientCertificates::default();
    };
    let resolved = settings.resolved();
    let layer = resolved
        .effective(&TLS_CLIENT_CERTIFICATES)
        .map(|effective| effective.layer);
    ClientCertificates::listed(
        resolved.value(&TLS_CLIENT_CERTIFICATES),
        run.keys.secrets().clone(),
        layer,
        Some(run.identity.id().clone()),
    )
    .unwrap_or_else(|failure| {
        tracing::warn!(%failure, "`tls.client_certificates` cannot be read, so no client certificate is presented");
        ClientCertificates::default()
    })
}
