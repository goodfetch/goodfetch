//! The Politeness a live Run shares (ADRs 0053, 0138 and 0145): the
//! per-user Politeness file the engine's Runs share, or, under
//! `politeness.sharing = run`, one of the Run's own in memory, opened on
//! the Run's first ask, with the holder its Permits name. The Runs'
//! registry builds it when the Run opens, with what watches the file's
//! storage failures, which stays the registry's: it sets no stop signal
//! itself (ADR 0145's note of 2026-11-10).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use goodfetch_protocol::politeness::store::{POLITENESS_STORE, PolitenessStoreConfiguration};
use goodfetch_protocol::politeness::{POLITENESS_DELEGATION, POLITENESS_SHARING};
use goodfetch_protocol::secrets::TIMEOUT_SECRET;
use goodfetch_protocol::settings::{TIMEOUT_ACTION, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
use tokio::sync::{OnceCell, watch};

use super::store::PolitenessStore;
use super::{
    Holder, HolderGone, OwnPoliteness, Politeness, PolitenessError, PolitenessOptions,
    PolitenessTables, StoreDegradedStatus,
};
use crate::clock::Clock;
use crate::dns::HostMapping;
use crate::mask::Redaction;
use crate::secrets::{Purpose, Secrets};
use crate::settings::Resolved;
use crate::tasks::TaskOwner;

/// What the Runs' registry does with the storage failures of the
/// Politeness file a Run opened, naming the file's folder: it watches
/// them, and stops the Run at its next safe point at the first (ADR 0122).
pub type OnStorageFailures =
    Box<dyn Fn(watch::Receiver<Option<String>>, Option<&Path>) + Send + Sync>;

/// What the Runs' registry does when a Run opens a store-backed Politeness:
/// watches its degraded status to emit `politeness.store_degraded` on the
/// Run's event stream and record a `politeness_store_degraded` warning in
/// its report (ADRs 0024 and 0053).
pub type OnStoreDegraded = Box<dyn Fn(watch::Receiver<StoreDegradedStatus>) + Send + Sync>;

/// The per-user Politeness file and optional Politeness store the engine's
/// Runs share, opened the first time one shares them (ADR 0053), as one
/// engine of the user.
pub struct SharedPoliteness {
    file: OnceCell<Politeness>,
    stores: crate::sync::Mutex<Stores>,
    path: PathBuf,
    options: PolitenessOptions,
    tables: Vec<PolitenessTables>,
    holder_gone: HolderGone,
    engine: String,
    clock: Clock,
    secrets: Secrets,
    /// The engine's Politeness store, whose tasks serve each Politeness in
    /// memory: not a Run's, since a Run keeps its Politeness while it ends,
    /// and its owner waits for its tasks, a file's actor among them.
    owner: TaskOwner,
}

/// One Politeness store, opened by the first of the Runs that ask for it
/// while the others wait for that one open.
struct StoreCell {
    configuration: PolitenessStoreConfiguration,
    politeness: OnceCell<Politeness>,
}

/// The Politeness stores the engine's Runs open. Its lock is held only to
/// find or keep a cell, never while one opens, so a store slow to open holds
/// up only the Runs that name it.
#[derive(Default)]
struct Stores {
    /// The store opened last, kept for the Runs to come.
    latest: Option<Arc<StoreCell>>,
    /// Every store a Run is opening, and the latest.
    known: Vec<Weak<StoreCell>>,
}

impl Stores {
    /// The cell of the store `configuration` names, a new one when no Run is
    /// opening it and it is not the latest.
    fn cell(&mut self, configuration: &PolitenessStoreConfiguration) -> Arc<StoreCell> {
        self.known.retain(|cell| cell.strong_count() > 0);
        if let Some(cell) = self
            .known
            .iter()
            .filter_map(Weak::upgrade)
            .find(|cell| cell.configuration == *configuration)
        {
            return cell;
        }
        let cell = Arc::new(StoreCell {
            configuration: configuration.clone(),
            politeness: OnceCell::new(),
        });
        self.known.push(Arc::downgrade(&cell));
        cell
    }
}

/// What the file and optional store the engine's Runs share open from.
pub struct SharedPolitenessParts {
    /// The file.
    pub path: PathBuf,
    /// Its options, which a Politeness of a Run's own takes too.
    pub options: PolitenessOptions,
    /// The tables a Product's composition adds to it.
    pub tables: Vec<PolitenessTables>,
    /// Whether the Run that took Permits is gone.
    pub holder_gone: HolderGone,
    /// The engine's name in it.
    pub engine: String,
    /// The engine's clock (ADR 0059), for store heartbeat and Delegation expiry.
    pub clock: Clock,
    /// The engine's Secrets driver, which resolves `politeness.store.password`.
    pub secrets: Secrets,
    /// The engine's Politeness store.
    pub owner: TaskOwner,
}

impl SharedPoliteness {
    /// The file `parts` name, opened on the first Run's ask.
    pub fn new(parts: SharedPolitenessParts) -> Self {
        Self {
            file: OnceCell::new(),
            stores: crate::sync::Mutex::owned(Stores::default(), parts.owner.state_owner()),
            path: parts.path,
            options: parts.options,
            tables: parts.tables,
            holder_gone: parts.holder_gone,
            engine: parts.engine,
            clock: parts.clock,
            secrets: parts.secrets,
            owner: parts.owner,
        }
    }

    /// The file, opened now if it is not yet.
    async fn file(&self) -> Result<Politeness, PolitenessError> {
        self.file
            .get_or_try_init(|| {
                Politeness::open(
                    self.path.clone(),
                    &self.options,
                    self.tables.clone(),
                    self.holder_gone,
                    self.engine.clone(),
                    &self.owner,
                )
            })
            .await
            .cloned()
    }

    /// The Politeness store `configuration` names, connected once and reused
    /// across every `shared` Run of this engine (ADR 0053).
    async fn store(
        &self,
        configuration: &PolitenessStoreConfiguration,
        settings: &Resolved,
    ) -> Result<Politeness, PolitenessError> {
        let longest_timeout = settings
            .get::<Duration>(&TIMEOUT_NAVIGATION)
            .max(settings.get::<Duration>(&TIMEOUT_FIRST_BYTE))
            .max(settings.get::<Duration>(&TIMEOUT_ACTION));
        let cell = self.stores.lock().cell(configuration);
        let mut opened = false;
        let politeness = cell
            .politeness
            .get_or_try_init(|| {
                opened = true;
                self.open_store(configuration, settings, longest_timeout)
            })
            .await?
            .clone();
        if opened {
            let replaced = self.stores.lock().latest.replace(cell);
            drop(replaced);
        } else if longest_timeout > Duration::ZERO {
            politeness.report_store_timeout(longest_timeout).await;
        }
        Ok(politeness)
    }

    /// Opens the Politeness store `configuration` names: its password, its
    /// connections, then the Politeness served from it.
    async fn open_store(
        &self,
        configuration: &PolitenessStoreConfiguration,
        settings: &Resolved,
        longest_timeout: Duration,
    ) -> Result<Politeness, PolitenessError> {
        let password = match &configuration.password {
            Some(reference) => {
                let timeout = settings.get::<Duration>(&TIMEOUT_SECRET);
                let resolver = self.secrets.for_run_under(settings, timeout, Redaction::On);
                let layer = settings.effective(&POLITENESS_STORE).map(|e| e.layer);
                let purpose = Purpose {
                    placeholder: POLITENESS_STORE.name,
                    domain: None,
                    domains: &[],
                    layer,
                    run_id: None,
                };
                Some(
                    resolver
                        .resolve(reference, &purpose)
                        .await
                        .map_err(|error| PolitenessError::Store(error.to_string()))?,
                )
            }
            None => None,
        };
        let resolve = HostMapping::of(settings);
        let waits = settings.waits();
        let default_waits = crate::waits::Waits::catalog_defaults();
        let mut options = self.options.clone();
        if options.store_delegation_ttl == default_waits.politeness_delegation_ttl {
            options.store_delegation_ttl = waits.politeness_delegation_ttl;
        }
        if options.store_permit_lease == default_waits.politeness_permit_lease {
            options.store_permit_lease = waits.politeness_permit_lease;
        }
        if options.store_heartbeat_ttl == default_waits.politeness_heartbeat_ttl {
            options.store_heartbeat_ttl = waits.politeness_heartbeat_ttl;
        }
        if options.store_reconnect_initial == default_waits.politeness_reconnect_initial {
            options.store_reconnect_initial = waits.politeness_reconnect_initial;
        }
        options.store_degraded_max = waits.politeness_degraded_max;
        options.store_reconnect_max = waits.politeness_reconnect_max;
        options.store_tick_min = waits.politeness_store_tick_min;
        options.store_tick_max = waits.politeness_store_tick_max;
        options.busy_timeout = waits.store_busy_short;
        options.wake_grace = waits.politeness_wake_grace;
        if longest_timeout > Duration::ZERO
            && options.store_request_timeout == default_waits.politeness_request_timeout
        {
            options.store_request_timeout = longest_timeout;
        }
        let command_timeout = options
            .store_heartbeat_ttl
            .min(waits.politeness_command_timeout);
        let connected =
            PolitenessStore::connect_with_resolve(configuration, password.as_ref(), &resolve)
                .await
                .map_err(|error| PolitenessError::Store(error.to_string()))?
                .with_command_timeout(command_timeout);
        Politeness::open_store(
            connected,
            &options,
            self.engine.clone(),
            self.clock,
            &self.owner,
        )
        .await
    }

    /// Opens an in-memory Politeness owned directly by a Run's admission.
    fn open_own(&self, settings: &Resolved) -> (Politeness, OwnPoliteness) {
        let mut options = self.options.clone();
        options.wake_grace = settings.waits().politeness_wake_grace;
        Politeness::own(&options)
    }

    /// Opens an actor-served in-memory Politeness under the engine's store owner.
    fn open_in_memory(&self, settings: &Resolved) -> Result<Politeness, PolitenessError> {
        let mut options = self.options.clone();
        options.wake_grace = settings.waits().politeness_wake_grace;
        Politeness::in_memory(&options, &self.owner)
    }

    /// Opens the shared file Politeness and registers `on_storage_failures` for
    /// its folder.
    async fn file_for_run(
        &self,
        on_storage_failures: &OnStorageFailures,
    ) -> Result<Politeness, PolitenessError> {
        let file = self.file().await?;
        on_storage_failures(file.storage_failures(), self.path.parent());
        Ok(file)
    }

    /// Serves a Run's own Politeness on the engine's store actor owner.
    fn serve_own(&self, own: OwnPoliteness) -> Result<(), PolitenessError> {
        own.serve_on(&self.owner)
    }
}

/// A Run's Politeness of its own (`politeness.sharing = run`), as its
/// admission comes to hold it (#2171).
enum OwnHolding {
    /// Its admission has not opened: one opened now waits for it.
    Before,
    /// Opened, waiting for its admission to hold it.
    Waiting(Box<OwnPoliteness>),
    /// Its admission opened, or its driver opens none: one opened now is
    /// served by an actor.
    After,
}

/// The Politeness a live Run shares, once it asked for it, and the holder
/// its Permits name. Each clone is the same value: one opens it for all.
#[derive(Clone)]
pub struct RunPoliteness(Arc<Opening>);

/// What a [`RunPoliteness`] holds.
struct Opening {
    shared: Arc<SharedPoliteness>,
    opened: OnceCell<Politeness>,
    /// The Politeness of its own that its admission comes to hold.
    own: crate::sync::AsyncMutex<OwnHolding>,
    /// Whether this Run's waiters and Delegations have already been withdrawn
    /// (for example by `Admission::close`), so Run end does not send a
    /// duplicate `STOP_WAITING` transaction.
    stopped: crate::sync::AtomicBool,
    run_id: String,
    epoch: u64,
    folder: PathBuf,
    on_storage_failures: OnStorageFailures,
    on_store_degraded: Option<OnStoreDegraded>,
}

/// What a live Run's Politeness is built from.
pub struct RunPolitenessParts {
    /// The file the engine's Runs share.
    pub shared: Arc<SharedPoliteness>,
    /// The Run's ID, which its Permits name.
    pub run_id: String,
    /// Its run epoch, which its Permits name.
    pub epoch: u64,
    /// Its folder, which its Permits name.
    pub folder: PathBuf,
    /// Whether its driver opens an admission, which comes to hold a
    /// Politeness of its own.
    pub admits: bool,
    /// What watches the storage failures of the file once it opens.
    pub on_storage_failures: OnStorageFailures,
    /// What watches degraded periods of the Politeness store once opened.
    pub on_store_degraded: Option<OnStoreDegraded>,
    /// The Run's owner, notified if a panic interrupts this lock (ADR 0148).
    pub owner: crate::sync::StateOwner,
}

impl RunPoliteness {
    /// A Run's, which has asked for none yet.
    pub fn new(parts: RunPolitenessParts) -> Self {
        Self(Arc::new(Opening {
            shared: parts.shared,
            opened: OnceCell::new(),
            own: crate::sync::AsyncMutex::owned(
                if parts.admits {
                    OwnHolding::Before
                } else {
                    OwnHolding::After
                },
                parts.owner,
            ),
            stopped: crate::sync::AtomicBool::new(false),
            run_id: parts.run_id,
            epoch: parts.epoch,
            folder: parts.folder,
            on_storage_failures: parts.on_storage_failures,
            on_store_degraded: parts.on_store_degraded,
        }))
    }

    /// The Politeness the Run's own code shares for keys outside
    /// admission, such as a proxy's (ADRs 0053 and 0088), and the holder
    /// its Permits name: the per-user Politeness file, or, when `settings`
    /// set `politeness.sharing` to `run`, one of its own in memory. Each
    /// ask answers the one its first opened.
    ///
    /// # Errors
    ///
    /// When the Politeness file cannot be opened.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn open(&self, settings: &Resolved) -> Result<(Politeness, Holder), PolitenessError> {
        let sharing = settings.get::<&str>(&POLITENESS_SHARING);
        let own = sharing == "run";
        let store_value = settings.value(&POLITENESS_STORE);
        let store_config = if sharing == "shared" && !store_value.is_null() {
            Some(PolitenessStoreConfiguration::read(store_value).map_err(PolitenessError::Store)?)
        } else {
            None
        };
        let this = &*self.0;
        let politeness = this
            .opened
            .get_or_try_init(|| async {
                if own {
                    let mut holding = this.own.lock().await;
                    if let OwnHolding::Before = *holding {
                        // Its admission holds it once it opens, which its
                        // driver does before any of its tasks waits on it.
                        let (politeness, own) = this.shared.open_own(settings);
                        *holding = OwnHolding::Waiting(Box::new(own));
                        return Ok(politeness);
                    }
                    return this.shared.open_in_memory(settings);
                }
                if let Some(config) = &store_config {
                    let store = this.shared.store(config, settings).await?;
                    if let Some(watch_degraded) = &this.on_store_degraded {
                        watch_degraded(store.store_degraded());
                    }
                    return Ok(store);
                }
                this.shared.file_for_run(&this.on_storage_failures).await
            })
            .await?
            .clone();
        let holder = Holder {
            run_id: this.run_id.clone(),
            epoch: this.epoch,
            run_folder: this.folder.clone(),
            delegates: settings.get::<bool>(&POLITENESS_DELEGATION),
        };
        Ok((politeness, holder))
    }

    /// The Politeness of its own its admission comes to hold, as it opens,
    /// if one was opened before: from then on one opened is served by an
    /// actor.
    pub(crate) async fn held_by_admission(&self) -> Option<OwnPoliteness> {
        match std::mem::replace(&mut *self.0.own.lock().await, OwnHolding::After) {
            OwnHolding::Waiting(own) => Some(*own),
            OwnHolding::Before | OwnHolding::After => None,
        }
    }

    /// Serves `own`, a Politeness of its own its admission does not hold,
    /// by an actor of the engine's Politeness store.
    ///
    /// # Errors
    ///
    /// When the actor cannot start.
    pub(crate) fn serve(&self, own: OwnPoliteness) -> Result<(), PolitenessError> {
        self.0.shared.serve_own(own)
    }

    /// Marks this Run's Politeness waiters and Delegations as already
    /// withdrawn, so [`Self::stop_waiting`] at Run end is a no-op.
    pub(crate) fn mark_stopped(&self) {
        self.0.stopped.store(true, crate::sync::Ordering::Release);
    }

    /// Withdraws this Run's waiters and releases any Delegations it still
    /// holds on the shared Politeness, if this Run opened one and has not
    /// already withdrawn them (ADR 0142).
    ///
    /// A Run that never opened Politeness, or that opened an in-memory
    /// per-Run Politeness (`politeness.sharing = "run"`), does nothing: an
    /// in-memory instance has no shared Delegations or cross-Run waiters, and
    /// its `OwnPoliteness` receiver may still be held unpolled in
    /// `OwnHolding::Waiting` if the Run ended before opening `Admission`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves any remaining cleanup to another engine's
    /// reclaim.
    pub(crate) async fn stop_waiting(&self, now: SystemTime) {
        let Some(politeness) = self.0.opened.get() else {
            return;
        };
        if politeness.held_in_memory() {
            return;
        }
        if self.0.stopped.swap(true, crate::sync::Ordering::AcqRel) {
            return;
        }
        let holder = Holder {
            run_id: self.0.run_id.clone(),
            epoch: self.0.epoch,
            run_folder: self.0.folder.clone(),
            delegates: true,
        };
        if let Err(error) = politeness.stop_waiting(&holder, now).await {
            tracing::warn!(
                %error,
                run_id = %self.0.run_id,
                "a stopped Run's Politeness waiters and Delegations were not withdrawn"
            );
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests use deterministic Clock::paused and Entropy::seeded (ADR 0059)"
)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::secret_reference::{Provider, SecretReference};
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_test_support::TestEnv;
    use secrecy::SecretString;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    use super::{
        PolitenessError, PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::entropy::Entropy;
    use crate::home::Home;
    use crate::secrets::{
        Carried, ConfigProblem, Keychain, ProviderFailure, ProviderInputs, Resolving,
        SecretProvider, Secrets,
    };
    use crate::settings::{Layers, Values, resolve};
    use crate::sync::{AtomicBool, AtomicU64, Ordering};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    fn run_sharing_settings() -> crate::settings::Resolved {
        let serde_json::Value::Object(set) = json!({ "politeness": { "sharing": "run" } }) else {
            unreachable!("object literal")
        };
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                &set,
                Product::Collie,
            )
            .unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Collie, Product::Collie).unwrap()
    }

    /// A Secret provider that counts the passwords asked of it, and answers
    /// each once the test releases it.
    struct PasswordGate {
        attempts: AtomicU64,
        release: tokio::sync::Semaphore,
        password: Option<&'static str>,
    }

    impl PasswordGate {
        fn attempts(&self) -> u64 {
            self.attempts.load(Ordering::Relaxed)
        }
    }

    impl SecretProvider for PasswordGate {
        fn resolve<'a>(&'a self, _: &'a SecretReference) -> Resolving<'a> {
            Box::pin(async move {
                self.attempts.fetch_add(1, Ordering::Relaxed);
                let _permit = self.release.acquire().await.unwrap();
                self.password
                    .map(SecretString::from)
                    .ok_or(ProviderFailure::Missing)
            })
        }

        fn check_config(&self) -> Result<(), ConfigProblem> {
            Ok(())
        }
    }

    /// Settings naming the Politeness store `namespace` on loopback `port`.
    fn store_settings(namespace: &str, port: u16) -> crate::settings::Resolved {
        let config = json!({
            "politeness": {
                "sharing": "shared",
                "store": {
                    "namespace": namespace,
                    "addressing": { "kind": "server", "url": format!("redis://127.0.0.1:{port}") },
                    "password": "env:STORE_PASSWORD"
                }
            }
        });
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                config.as_object().unwrap(),
                Product::Collie,
            )
            .unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Collie, Product::Collie).unwrap()
    }

    /// Two Runs of one engine, whose store passwords come from the gate,
    /// which answers `password`, or that it is missing.
    fn store_runs(
        env: &TestEnv,
        owner: &Arc<TaskOwner>,
        password: Option<&'static str>,
    ) -> ([RunPoliteness; 2], Arc<PasswordGate>) {
        let gate = Arc::new(PasswordGate {
            attempts: AtomicU64::new(0),
            release: tokio::sync::Semaphore::new(0),
            password,
        });
        let provider = Arc::clone(&gate) as Arc<dyn SecretProvider>;
        let clock = Clock::paused(env.start_time());
        let home = Home::new(env.home().to_path_buf());
        let secrets = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::new(AuditLog::of(&home, None, Arc::clone(owner))),
            Arc::clone(owner),
            clock,
        )
        .with_configured(
            Provider::Environment,
            Arc::new(move |_: &ProviderInputs<'_>| Arc::clone(&provider)),
        );
        let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
            path: home.politeness_file(),
            options: PolitenessOptions::default(),
            tables: Vec::new(),
            holder_gone: |_, _| false,
            engine: "store-test".to_owned(),
            clock,
            secrets,
            owner: owner.part("Politeness store"),
        }));
        let runs = ["run-1", "run-2"].map(|id| {
            RunPoliteness::new(RunPolitenessParts {
                shared: Arc::clone(&shared),
                run_id: id.to_owned(),
                epoch: 1,
                folder: env.home().join(id),
                admits: false,
                on_storage_failures: Box::new(|_, _| {}),
                on_store_degraded: None,
                owner: owner.state_owner(),
            })
        });
        (runs, gate)
    }

    struct Woken(AtomicBool);

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Polls `opening` once, which must wait, and answers whether it is
    /// woken from then on.
    fn assert_pending<F: Future>(opening: std::pin::Pin<&mut F>) -> Arc<Woken> {
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = std::task::Waker::from(Arc::clone(&woken));
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(opening.poll(&mut cx).is_pending());
        woken
    }

    /// Answers every RESP2 command of `socket` as a store with nothing in it
    /// answers the ones that open it: a loaded script's hash, `OK` otherwise.
    async fn answer_empty(socket: tokio::net::TcpStream) -> std::io::Result<()> {
        let (read, mut write) = socket.into_split();
        let mut read = BufReader::new(read);
        let mut line = String::new();
        while read.read_line(&mut line).await? > 0 {
            let parts: usize = line.trim_end()[1..].parse().unwrap();
            let mut command = Vec::new();
            for _ in 0..parts {
                line.clear();
                read.read_line(&mut line).await?;
                let length: usize = line.trim_end()[1..].parse().unwrap();
                let mut part = vec![0; length + 2];
                read.read_exact(&mut part).await?;
                part.truncate(length);
                command.push(String::from_utf8(part).unwrap());
            }
            line.clear();
            let answer = match command.as_slice() {
                [script, load, body] if script == "SCRIPT" && load == "LOAD" => {
                    format!("+{}\r\n", redis::Script::new(body).get_hash())
                }
                _ => "+OK\r\n".to_owned(),
            };
            write.write_all(answer.as_bytes()).await?;
        }
        Ok(())
    }

    /// A Run whose Secret provider is slow to answer its store's password
    /// holds up no Run that names another store.
    ///
    /// Covers: `story:3-83`
    #[test]
    fn a_slow_store_password_does_not_hold_up_a_run_of_another_store() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let ([first, second], gate) = store_runs(&env, &owner, None);
            let (one, two) = (store_settings("one", 6379), store_settings("two", 6379));
            let mut slow = Box::pin(first.open(&one));
            let mut other = Box::pin(second.open(&two));

            assert_pending(slow.as_mut());
            assert_pending(other.as_mut());
            assert_eq!(
                gate.attempts(),
                2,
                "the second Run asks for its own store's password while the first waits"
            );

            gate.release.add_permits(1);
            let (slow, other) = tokio::join!(slow, other);
            assert!(matches!(slow, Err(PolitenessError::Store(_))));
            assert!(matches!(other, Err(PolitenessError::Store(_))));
            owner.stop().await;
        });
    }

    /// Two Runs that open the same store at once share one connection: its
    /// password is asked for once.
    ///
    /// Covers: `story:3-83`
    #[test]
    fn runs_opening_the_same_store_at_once_share_one_connection() {
        let env = TestEnv::new();
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let settings = store_settings("same", listener.local_addr().unwrap().port());
            let connected = Arc::new(AtomicU64::new(0));
            let accepted = Arc::clone(&connected);
            let sockets = owner.child();
            let stopped = owner.token().clone();
            owner.spawn(async move {
                while let Some(Ok((socket, _))) =
                    stopped.run_until_cancelled(listener.accept()).await
                {
                    accepted.fetch_add(1, Ordering::Relaxed);
                    let stopped = stopped.clone();
                    sockets.spawn(async move {
                        stopped.run_until_cancelled(answer_empty(socket)).await;
                    });
                }
                sockets.stop().await;
            });
            let ([first, second], gate) = store_runs(&env, &owner, Some("hunter2"));
            let mut opening = Box::pin(first.open(&settings));
            let mut joining = Box::pin(second.open(&settings));

            assert_pending(opening.as_mut());
            assert_pending(joining.as_mut());
            assert_eq!(gate.attempts(), 1, "the second Run joins the first's open");

            gate.release.add_permits(1);
            let (opened, joined) = tokio::join!(opening, joining);
            opened.unwrap();
            joined.unwrap();
            assert_eq!(gate.attempts(), 1, "the store is opened once");
            assert_eq!(
                connected.load(Ordering::Relaxed),
                2,
                "one connection for its commands and one for its wakes"
            );
            owner.stop().await;
        });
    }

    /// A Run that leaves while it opens a store hands the open over to the
    /// Run waiting for the same one.
    ///
    /// Covers: `story:3-83`
    #[test]
    fn a_run_waiting_for_a_store_opens_it_when_the_run_opening_it_leaves() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let ([first, second], gate) = store_runs(&env, &owner, None);
            let settings = store_settings("left", 6379);
            let mut opening = Box::pin(first.open(&settings));
            let mut waiting = Box::pin(second.open(&settings));

            assert_pending(opening.as_mut());
            let woken = assert_pending(waiting.as_mut());
            assert_eq!(gate.attempts(), 1);
            assert!(!woken.0.load(Ordering::Relaxed));

            drop(opening);
            assert!(woken.0.load(Ordering::Relaxed));
            gate.release.add_permits(1);
            assert!(matches!(waiting.await, Err(PolitenessError::Store(_))));
            assert_eq!(gate.attempts(), 2);
            owner.stop().await;
        });
    }

    /// A Run with `admits: true` and `politeness.sharing = "run"` that opens
    /// Politeness (leaving `OwnHolding::Waiting`) and ends before
    /// `held_by_admission` hands the `OwnPoliteness` to `Admission` must not
    /// deadlock in `stop_waiting` and must charge no round trips.
    #[test]
    fn stop_waiting_returns_immediately_for_unhanded_in_memory_own_politeness() {
        let env = TestEnv::new();
        let settings = run_sharing_settings();
        let work = CountedWork::default();
        let home = Home::new(env.home().to_path_buf());

        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(env.start_time());
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let secrets = Secrets::new(
                Carried {
                    environment: BTreeMap::new(),
                    keychain: Keychain::absent(),
                    home: home.clone(),
                    entropy: Entropy::seeded(env.seed()),
                },
                Arc::new(AuditLog::of(&home, None, Arc::clone(&owner))),
                Arc::clone(&owner),
                clock,
            );
            let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
                path: home.politeness_file(),
                options: PolitenessOptions {
                    work: work.clone(),
                    ..PolitenessOptions::default()
                },
                tables: Vec::new(),
                holder_gone: |_, _| false,
                engine: "test-engine".to_owned(),
                clock,
                secrets,
                owner: owner.part("Politeness store"),
            }));
            let run_politeness = RunPoliteness::new(RunPolitenessParts {
                shared,
                run_id: "r-unhanded".to_owned(),
                epoch: 1,
                folder: env.home().join("run"),
                admits: true,
                on_storage_failures: Box::new(|_, _| {}),
                on_store_degraded: None,
                owner: owner.state_owner(),
            });

            let (politeness, _holder) = run_politeness.open(&settings).await.unwrap();
            assert!(politeness.held_in_memory());

            tokio::time::timeout(
                Duration::from_secs(1),
                run_politeness.stop_waiting(env.start_time()),
            )
            .await
            .expect("stop_waiting must return immediately for in-memory RunPoliteness");

            owner.stop().await;
        });

        assert_eq!(work.read(Row::PolitenessReadRoundTrips), 0);
    }
}
