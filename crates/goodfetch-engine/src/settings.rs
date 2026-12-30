//! Settings (ADR 0028 as amended by ADRs 0083, 0087 and 0098): every engine
//! parameter resolves through five layers, from its built-in default
//! through the Operator policy, user and project configuration and a
//! Recipe to the run, with locks, caps, a Recipe's exposed bounds and each
//! key's authority, and every effective value can say which layer set it
//! and which locked it (`config explain`, the run report). Both Products
//! read one major's Operator policy and user configuration from Goodfetch
//! home, each applying its own keys and listing the other's.
//!
//! Its interface: [`Settings`] reads the machine's layers and resolves a
//! Run's [`RunSettings`], and keeps the engine's snapshot of the machine's
//! settings, [`MachineSettings`], for the work that reads them outside any
//! Run, such as the Resource governor and the Audit log; [`resolve`] is the
//! pure resolver over [`Layers`];
//! [`SettingsError`] is every refusal, with its Error code; the files'
//! reading and rewriting and the environment map's check are its other
//! entries.

mod environment;
mod error;
mod files;
mod hosts;
mod keys;
mod resolve;
mod scopes;
#[cfg(test)]
mod tests;
mod values;

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::recipe::RecipeManifest;
use goodfetch_protocol::settings::{ProjectSettings, RunOrigin, SettingsLayer};
use serde_json::{Map, Value};

pub use environment::{check_environment, deployment_variable, taken_value};
pub use error::SettingsError;
pub(crate) use error::not_registrable;
pub(crate) use files::json_of_table;
pub use files::{
    LOWEST_MINOR_KEY, MachineLayers, SettingsFiles, configuration, find_project,
    fuzz_settings_file, operator_policy, policy_version, project_settings, remove, rewrite, set,
    user_configuration, user_configuration_with_members,
};
pub use hosts::HostEntry;
pub use keys::arrived_in;
pub(crate) use keys::fixed_keys;
pub use resolve::{
    Effective, HostDefaults, Layers, Policy, Recipe, Resolved, RunRecipe, SettingValue, Unapplied,
    catalog_default, catalog_value, check_recipe_entry_in_product, check_recipe_may_set,
    get_or_default, resolve, value_as,
};
pub use scopes::{
    InheritedUnapplied, SplitSettings, beneath_connection, check_client_bounds, check_scope,
};
pub(crate) use scopes::{split_connection_for_run, split_connection_for_staging};
pub use values::{
    SessionSourcePolicy, Values, check_session_source, check_session_source_for_key,
    check_session_source_policy, is_valid_html_attribute, setting,
};
pub(crate) use values::{WidenedSourceDomains, by_entry, widened_source_domains};

use crate::tasks::TaskOwner;

/// The engine's settings: where its machine's layers are, and the Product
/// whose keys it applies.
#[derive(Clone)]
pub struct Settings(Arc<Inner>);

impl std::fmt::Debug for Settings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Settings")
            .field("files", &self.0.files)
            .field("product", &self.0.product)
            .finish_non_exhaustive()
    }
}

struct Inner {
    files: SettingsFiles,
    product: Product,
    owner: TaskOwner,
    work: CountedWork,
    host: Host,
    group_member: crate::sync::Mutex<Option<String>>,
    changes: tokio::sync::broadcast::Sender<()>,
    snapshot: Snapshot,
}

/// The engine's snapshot of the machine's settings (ADR 0140): read when
/// first asked for, as the engine starts, and again at each read of the
/// machine's layers, a Run's admission included, and after each of the
/// engine's own writes of its files.
struct Snapshot {
    /// The first read, for an engine that kept none before it was asked.
    first: tokio::sync::OnceCell<()>,
    /// Monotonic read ticket counter, kept outside `kept` so starting a read
    /// never fires a spurious `watch` notification before disk I/O publishes
    /// the new snapshot.
    begun: crate::sync::AtomicU64,
    /// The latest published snapshot read.
    kept: tokio::sync::watch::Sender<Kept>,
}

/// What [`Snapshot`] holds: a read begun earlier than the one kept never
/// replaces it, so a slow read cannot bring back a value a later one
/// changed.
#[derive(Default)]
struct Kept {
    /// The number of the read kept, 0 for none.
    read: u64,
    /// What it read.
    machine: Option<Arc<MachineSettings>>,
}

/// Subscription to every update of the engine's machine settings snapshot
/// (including local writes, Group-member replicated writes, and Run-admission
/// reads), without firing the Lead Daemon's peer-replication broadcast.
pub(crate) struct SnapshotUpdates(tokio::sync::watch::Receiver<Kept>);

impl SnapshotUpdates {
    /// Returns the latest kept machine settings snapshot (loading the initial
    /// snapshot if none is kept yet) and marks that exact version seen
    /// atomically so no concurrent update can be lost or spuriously
    /// re-delivered.
    pub(crate) async fn current(&mut self, settings: &Settings) -> Arc<MachineSettings> {
        settings.ensure_initial_snapshot().await;
        self.0
            .borrow_and_update()
            .machine
            .clone()
            .expect("invariant: ensure_initial_snapshot keeps a read before returning")
    }

    pub(crate) async fn changed(&mut self) -> Result<(), tokio::sync::watch::error::RecvError> {
        self.0.changed().await
    }
}

/// The machine's settings as one read of them found: its Operator policy
/// and user configuration, and what they resolve to on the engine's
/// Product before any Run, on the catalog's defaults and those of the
/// Product version.
#[derive(Debug)]
pub struct MachineSettings {
    layers: Result<MachineLayers, SettingsError>,
    resolved: Result<Resolved, SettingsError>,
    /// Parsed Operator policy when `operator-policy.toml` itself parsed cleanly
    /// (even if user configuration failed to parse or conflicted with it), so
    /// Operator `[lock]` / `[cap]` bounds on `saved_identity.max_unused_age`
    /// cannot be bypassed by a broken or conflicting user configuration.
    operator_policy: Option<Policy>,
}

impl MachineSettings {
    fn of(
        layers: Result<MachineLayers, SettingsError>,
        operator_policy: Option<Policy>,
        engine: Product,
    ) -> Self {
        let resolved = layers.clone().and_then(|machine| machine.resolve(engine));
        Self {
            layers,
            resolved,
            operator_policy,
        }
    }

    /// The layers read.
    ///
    /// # Errors
    ///
    /// As [`SettingsFiles::load`].
    pub fn layers(&self) -> Result<&MachineLayers, &SettingsError> {
        self.layers.as_ref()
    }

    /// What they resolve to.
    ///
    /// # Errors
    ///
    /// As [`SettingsFiles::load`] and [`MachineLayers::resolve`].
    pub fn resolved(&self) -> Result<&Resolved, &SettingsError> {
        self.resolved.as_ref()
    }

    /// Derived wait durations from this snapshot's resolved settings, falling
    /// back to the catalog defaults when the machine settings failed to load
    /// (ADR 0059).
    #[must_use]
    pub fn waits(&self) -> crate::waits::Waits {
        self.resolved()
            .map_or_else(|_| crate::waits::Waits::catalog_defaults(), Resolved::waits)
    }

    /// Effective `saved_identity.max_unused_age` from this snapshot (ADRs 0028,
    /// 0035, 0098; #1047):
    ///
    /// - When machine settings resolve cleanly, returns the resolved duration
    ///   (default 30 days, or `None` when cleared to `null`).
    /// - When resolution fails (for example, broken `configuration.toml` or a
    ///   user `clear` that conflicts with Operator policy) and
    ///   `operator-policy.toml` itself parsed cleanly and locks or caps
    ///   `saved_identity.max_unused_age`, enforces the Operator policy's bound.
    /// - Otherwise (unreadable config with no Operator lock or cap on this
    ///   key), returns `None` so broken configuration never silently deletes
    ///   identities intended to be kept under `null`.
    pub(crate) fn saved_identity_max_unused_age(&self) -> Option<std::time::Duration> {
        use goodfetch_protocol::page::identity::SAVED_IDENTITY_MAX_UNUSED_AGE;
        if let Ok(resolved) = self.resolved() {
            return resolved.get::<Option<std::time::Duration>>(&SAVED_IDENTITY_MAX_UNUSED_AGE);
        }
        self.operator_policy_saved_identity_bound()
    }

    fn operator_policy_saved_identity_bound(&self) -> Option<std::time::Duration> {
        use goodfetch_protocol::page::identity::SAVED_IDENTITY_MAX_UNUSED_AGE;
        let policy = self.operator_policy.as_ref()?;
        let key = SAVED_IDENTITY_MAX_UNUSED_AGE.name;
        let locked = policy.lock.get(key).and_then(Value::as_u64);
        let capped = policy.cap.get(key).and_then(Value::as_u64);
        match (locked, capped) {
            (Some(lock_ms), Some(cap_ms)) => {
                Some(std::time::Duration::from_millis(lock_ms.min(cap_ms)))
            }
            (Some(ms), None) | (None, Some(ms)) => Some(std::time::Duration::from_millis(ms)),
            (None, None) => None,
        }
    }

    /// Configured `saved_identity.cookie_expiry_window` from this snapshot's
    /// resolved settings (default 3 days; `None` when cleared to `null`,
    /// ADR 0056).
    pub(crate) fn saved_identity_cookie_expiry_window(&self) -> Option<std::time::Duration> {
        use goodfetch_protocol::page::identity::{
            DEFAULT_COOKIE_EXPIRY_WINDOW_MS, SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW,
        };
        match self.resolved() {
            Ok(resolved) => {
                resolved.get::<Option<std::time::Duration>>(&SAVED_IDENTITY_COOKIE_EXPIRY_WINDOW)
            }
            Err(_) => Some(std::time::Duration::from_millis(
                DEFAULT_COOKIE_EXPIRY_WINDOW_MS,
            )),
        }
    }
}

/// How the engine finds its host's defaults, and what it found of those
/// every opening reads: found once, on first use, since finding them waits
/// for the sandbox probe.
struct Host {
    search: HostSearch,
    found: tokio::sync::OnceCell<HostDefaults>,
}

/// A search for the host's defaults.
pub type Finding = std::pin::Pin<Box<dyn std::future::Future<Output = HostDefaults> + Send>>;

/// How an engine finds its host's defaults, in two parts: those every
/// opening of a Run's settings reads, and those only asked for where their
/// value is needed, since asking may open the OS keychain, on Linux a
/// Secret Service session over D-Bus (issue 2204).
pub struct HostSearch {
    /// Finds those every opening reads, such as the sandbox probe's;
    /// called once, on first use.
    opening: Box<dyn Fn() -> Finding + Send + Sync>,
    /// Finds those only asked for, such as `run_state.key_reference`'s;
    /// called at each ask.
    asked: Box<dyn Fn() -> Finding + Send + Sync>,
    /// Those of `asked` already found, without finding anything.
    known: Box<dyn Fn() -> Option<HostDefaults> + Send + Sync>,
}

impl HostSearch {
    /// A search whose every default `opening` finds, none asked for.
    pub fn opening(find: impl Fn() -> Finding + Send + Sync + 'static) -> Self {
        Self {
            opening: Box::new(find),
            asked: Box::new(|| Box::pin(std::future::ready(HostDefaults::default()))),
            known: Box::new(|| Some(HostDefaults::default())),
        }
    }

    /// The same, with the defaults `asked` finds only where their value is
    /// needed, and `known` giving what it found, without finding anything:
    /// none before it first found them, and after, what it found.
    #[must_use]
    pub fn asking(
        self,
        asked: impl Fn() -> Finding + Send + Sync + 'static,
        known: impl Fn() -> Option<HostDefaults> + Send + Sync + 'static,
    ) -> Self {
        Self {
            asked: Box::new(asked),
            known: Box::new(known),
            ..self
        }
    }
}

/// What the Run keeps across resumes (ADRs 0096 and 0102).
#[derive(Default)]
pub(crate) struct ResumeSettings {
    pub(crate) recipe: Option<RunRecipe>,
    pub(crate) fixed: BTreeMap<String, SavedFixed>,
}

pub(crate) enum SavedFixed {
    Value(Value),
    Masked(Value),
}

/// What a scope that opens gives the resolver beside the machine's layers.
#[derive(Clone, Debug, Default)]
pub struct Opening {
    /// The Product the Run needs.
    pub run: Option<Product>,
    /// The project configuration the Client sent.
    pub project: Option<ProjectSettings>,
    /// The Recipe, when the Run is one's.
    pub recipe: Option<RecipeManifest>,
    /// The Connection's own settings, nested by key: resolved at the run layer
    /// beneath `settings` with `connection_acting_for_model`, so a per-call
    /// model invocation on a shared SDK Connection inherits trusted Connection
    /// settings without relaxing per-call restrictions (ADR 0092).
    pub connection_settings: Map<String, Value>,
    /// Whether the Connection itself acts for a model (`hello.surface`),
    /// independent of per-call `acting_for_model`.
    pub connection_acting_for_model: bool,
    /// The run layer's values, nested by key.
    pub settings: Map<String, Value>,
    /// Where the run layer's values came from.
    pub origin: Option<RunOrigin>,
    /// The run layer's values with the origin `registered`, by dotted key,
    /// which the Connection's SDK handlers give and every value of
    /// `settings` replaces (ADR 0104).
    pub registered: Map<String, Value>,
    /// Whether a Client acting for a model gave the run layer's values and
    /// the project configuration, so that a key no model sets is refused
    /// (ADR 0092).
    pub acting_for_model: bool,
    /// Whether the Client reached an Exposed Daemon, where the project
    /// configuration it sent keeps its rank with only the run layer's
    /// authority, so it widens nothing reserved to configuration (ADR
    /// 0083), and its `cdp_url` may not use loopback (ADR 0056).
    pub exposed: bool,
}

impl Settings {
    /// The settings of an engine of `product` whose layers are `files`,
    /// reading them on `owner`'s blocking policy, with the catalog's
    /// defaults.
    pub fn new(files: SettingsFiles, product: Product, owner: TaskOwner) -> Self {
        Self::with_host(
            files,
            product,
            owner,
            CountedWork::default(),
            HostSearch::opening(|| Box::pin(std::future::ready(HostDefaults::default()))),
        )
    }

    /// The same, with the defaults `search` finds for this host, each read
    /// of its layers counted on `work`.
    pub fn with_host(
        files: SettingsFiles,
        product: Product,
        owner: TaskOwner,
        work: CountedWork,
        search: HostSearch,
    ) -> Self {
        Self(Arc::new(Inner {
            files,
            product,
            owner,
            work,
            host: Host {
                search,
                found: tokio::sync::OnceCell::new(),
            },
            group_member: crate::sync::Mutex::new(None),
            changes: tokio::sync::broadcast::Sender::new(32),
            snapshot: Snapshot {
                first: tokio::sync::OnceCell::new(),
                begun: crate::sync::AtomicU64::new(0),
                kept: tokio::sync::watch::Sender::new(Kept::default()),
            },
        }))
    }

    /// Where its files are.
    pub fn files(&self) -> &SettingsFiles {
        &self.0.files
    }

    /// The Product whose keys it applies.
    pub fn product(&self) -> Product {
        self.0.product
    }

    /// Sets this engine's Group member name so `[group_member.<name>]`
    /// machine-specific settings apply on this member alone (ADRs 0028 and
    /// 0055).
    pub fn set_group_member(&self, member: Option<String>) {
        *self.0.group_member.lock() = member;
    }

    /// This engine's Group member name, if it belongs to a Daemon group.
    pub fn group_member(&self) -> Option<String> {
        self.0.group_member.lock().clone()
    }

    /// Subscribes to notifications sent whenever this engine writes its
    /// Operator policy or user configuration files (used by a Lead Daemon to
    /// push versioned updates to Group members, ADR 0055).
    pub fn subscribe_changes(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.0.changes.subscribe()
    }

    /// Subscribes to every refresh of this engine's kept machine settings
    /// snapshot (local writes, Group-member replicated cache writes, and
    /// Run-admission refreshes).
    pub(crate) fn subscribe_snapshot(&self) -> SnapshotUpdates {
        SnapshotUpdates(self.0.snapshot.kept.subscribe())
    }

    /// Notifies subscribers that one of this engine's settings files changed.
    pub fn notify_written(&self) {
        let _ = self.0.changes.send(());
    }

    /// Reads the raw TOML text of `layer`'s file (`OperatorPolicy` or
    /// `UserConfiguration`), returning `Ok(None)` when the file is absent.
    ///
    /// # Errors
    ///
    /// Any I/O error other than `NotFound`, or `InvalidInput` for another
    /// layer.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs a read-only file read on the blocking pool.
    pub async fn read_file_text(&self, layer: SettingsLayer) -> io::Result<Option<String>> {
        let path = match layer {
            SettingsLayer::OperatorPolicy => self.0.files.operator_policy().to_owned(),
            SettingsLayer::UserConfiguration => self.0.files.user_configuration().to_owned(),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("`{other:?}` has no machine settings file"),
                ));
            }
        };
        self.0
            .owner
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "reads a settings file on Settings' blocking TaskOwner"
                )]
                match std::fs::read_to_string(&path) {
                    Ok(text) => Ok(Some(text)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
    }

    /// Atomically writes (or removes when `content` is `None`) the cached
    /// TOML file for `layer` (`OperatorPolicy` or `UserConfiguration`) on a
    /// Group member and refreshes this engine's settings snapshot without
    /// firing `changes` (ADR 0055).
    ///
    /// # Errors
    ///
    /// Any filesystem error while writing or removing the file, or
    /// `InvalidInput` for another layer.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for completion; the blocking atomic
    /// file write and snapshot refresh may still finish in the background.
    pub async fn write_cached_file(
        &self,
        layer: SettingsLayer,
        content: Option<String>,
    ) -> io::Result<()> {
        let path = match layer {
            SettingsLayer::OperatorPolicy => self.0.files.operator_policy().to_owned(),
            SettingsLayer::UserConfiguration => self.0.files.user_configuration().to_owned(),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("`{other:?}` has no machine settings file"),
                ));
            }
        };
        let settings = self.clone();
        self.0
            .owner
            .blocking(move || {
                if let Some(text) = content {
                    if let Some(parent) = path.parent() {
                        crate::durable::create_folder(parent)?;
                    }
                    crate::durable::replace(&path, text.as_bytes())?;
                } else {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "removes a cached settings file on Settings' blocking TaskOwner"
                    )]
                    match std::fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                settings.read_blocking();
                Ok(())
            })
            .await
    }

    /// Reads the machine's layers now, and keeps them as the engine's
    /// snapshot, returning the snapshot read number alongside the layers.
    async fn machine_with_read(&self) -> Result<(MachineLayers, u64), SettingsError> {
        let settings = self.clone();
        self.0
            .owner
            .blocking(move || {
                let (machine, read) = settings.read_blocking_with_read();
                machine.layers.clone().map(|layers| (layers, read))
            })
            .await
    }

    /// Reads the machine's layers now, and keeps them as the engine's
    /// snapshot.
    ///
    /// # Errors
    ///
    /// As [`SettingsFiles::load`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the read to finish on its own.
    pub async fn machine(&self) -> Result<MachineLayers, SettingsError> {
        let settings = self.clone();
        self.0
            .owner
            .blocking(move || settings.machine_blocking())
            .await
    }

    /// Reads the machine's layers now, on the calling thread, and keeps
    /// them as the engine's snapshot: for work on the blocking policy
    /// already, such as an edit of the settings files under their lock.
    /// Blocking.
    ///
    /// # Errors
    ///
    /// As [`SettingsFiles::load`].
    pub(crate) fn machine_blocking(&self) -> Result<MachineLayers, SettingsError> {
        self.read_blocking().layers.clone()
    }

    async fn ensure_initial_snapshot(&self) {
        let snapshot = &self.0.snapshot;
        snapshot
            .first
            .get_or_init(|| async {
                if snapshot.kept.borrow().machine.is_none() {
                    self.refresh().await;
                }
            })
            .await;
    }

    /// The engine's snapshot of the machine's settings: read on the first
    /// call, as the engine starts, unless a read of the machine's layers
    /// kept one before; the one kept after. It reads no file once kept
    /// (ADR 0140): a hand edit of either file is seen at the engine's next
    /// read of them, a Run's admission or its own write of them at the
    /// latest.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves a read begun to finish on its own.
    pub async fn snapshot(&self) -> Arc<MachineSettings> {
        self.ensure_initial_snapshot().await;
        self.0
            .snapshot
            .kept
            .borrow()
            .machine
            .clone()
            .expect("invariant: ensure_initial_snapshot keeps a read before returning")
    }

    /// Returns the currently kept machine settings snapshot without I/O, or
    /// reads the machine's layers once synchronously on the calling thread
    /// before the first snapshot load completes. Blocking.
    pub(crate) fn snapshot_blocking(&self) -> Arc<MachineSettings> {
        if let Some(machine) = self.0.snapshot.kept.borrow().machine.clone() {
            return machine;
        }
        self.read_blocking()
    }

    /// Derived wait durations from the currently kept settings snapshot,
    /// reading no file and performing no I/O (ADR 0059, ADR 0140). Falls back
    /// to [`crate::waits::Waits::catalog_defaults`] before the first snapshot
    /// load completes.
    #[must_use]
    pub fn waits_now(&self) -> crate::waits::Waits {
        self.0
            .snapshot
            .kept
            .borrow()
            .machine
            .as_ref()
            .map_or_else(crate::waits::Waits::catalog_defaults, |machine| {
                machine.waits()
            })
    }

    /// Derived wait durations from the engine's settings snapshot, loading the
    /// snapshot on first call (ADR 0059, ADR 0140).
    ///
    /// # Cancel safety
    ///
    /// As [`Settings::snapshot`].
    pub async fn waits(&self) -> crate::waits::Waits {
        self.snapshot().await.waits()
    }

    /// Reads the machine's layers again into the snapshot: what the engine
    /// does after it wrote its own settings files.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the read to finish on its own.
    pub async fn refresh(&self) {
        let settings = self.clone();
        self.0
            .owner
            .blocking(move || {
                settings.read_blocking();
            })
            .await;
    }

    /// [`Settings::refresh`], on the calling thread, for work on the
    /// blocking policy already. Blocking.
    pub(crate) fn refresh_blocking(&self) {
        self.read_blocking();
    }

    /// Reads the machine's layers and keeps them unless a read begun after
    /// this one was kept first, each read counted on
    /// `F2.configuration_reads` whoever asked (ADR 0140). Blocking.
    fn read_blocking(&self) -> Arc<MachineSettings> {
        self.read_blocking_with_read().0
    }

    /// As [`Self::read_blocking`], returning the monotonic snapshot read ticket
    /// assigned to this read alongside the loaded layers. Blocking.
    fn read_blocking_with_read(&self) -> (Arc<MachineSettings>, u64) {
        self.0.work.count(Row::ConfigurationReads);
        let ticket = self
            .0
            .snapshot
            .begun
            .fetch_add(1, crate::sync::Ordering::Relaxed)
            + 1;
        let kept = &self.0.snapshot.kept;
        let member = self.group_member();
        let (loaded, parsed_policy) = if let Some(member) = member.as_deref() {
            self.0.files.load_for_snapshot(self.0.product, Some(member))
        } else {
            let stored = self.0.files.stored_group_member();
            self.0
                .files
                .load_for_snapshot(self.0.product, stored.as_deref())
        };
        let machine = Arc::new(MachineSettings::of(loaded, parsed_policy, self.0.product));
        kept.send_if_modified(|kept| {
            let later = ticket > kept.read;
            if later {
                kept.read = ticket;
                kept.machine = Some(Arc::clone(&machine));
            }
            later
        });
        (machine, ticket)
    }

    /// The defaults this host gives in place of the catalog's, those only
    /// asked for included: it opens the OS keychain if no one has.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the search to the next call.
    pub async fn host_defaults(&self) -> HostDefaults {
        let asked = (self.0.host.search.asked)().await;
        self.opening_defaults().await.and(asked)
    }

    /// Those of the defaults only asked for that this host already found,
    /// without opening anything: none before the OS keychain was first
    /// asked.
    pub fn known_host_defaults(&self) -> Option<HostDefaults> {
        (self.0.host.search.known)()
    }

    /// The defaults this host gives that every opening reads, found on the
    /// first call.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the search to the next call.
    async fn opening_defaults(&self) -> HostDefaults {
        let host = &self.0.host;
        host.found
            .get_or_init(|| (host.search.opening)())
            .await
            .clone()
    }

    /// [`Settings::open`], under every default this host gives, those only
    /// asked for included, so it opens the OS keychain if no one has: what
    /// `config explain` shows.
    ///
    /// # Errors
    ///
    /// As [`Settings::open`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future resolves nothing.
    pub async fn open_asked(
        &self,
        opening: Opening,
    ) -> Result<(RunSettings, MachineLayers), SettingsError> {
        let host = self.host_defaults().await;
        self.open_under(opening, None, host).await
    }

    /// Resolves the settings of a scope that opens with `opening`, against
    /// the machine's layers as they are now; refused before the scope opens
    /// (ADR 0083), a setting whose feature the engine does not build yet
    /// included, when a layer sets it away from its default. A default
    /// only asked for of the host is the catalog's here: it opens no OS
    /// keychain (issue 2204).
    ///
    /// # Errors
    ///
    /// Every refusal of [`SettingsError`], the first found.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future resolves nothing.
    pub async fn open(
        &self,
        opening: Opening,
    ) -> Result<(RunSettings, MachineLayers), SettingsError> {
        let host = self.opening_defaults().await;
        self.open_under(opening, None, host).await
    }

    /// As [`Self::open`], restoring the Recipe identity and any fixed key
    /// no current layer supplies (ADRs 0096 and 0102). A key a layer sets,
    /// even to its catalog default, stays explicit for the resume check.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future resolves nothing.
    pub(crate) async fn open_resumed(
        &self,
        opening: Opening,
        recorded: &ResumeSettings,
    ) -> Result<(RunSettings, Result<(), SettingsError>), SettingsError> {
        let host = self.opening_defaults().await;
        let acting_for_model = opening.acting_for_model;
        let (mut settings, _) = self
            .open_under(opening, recorded.recipe.clone(), host)
            .await?;
        // A live or finished Run needs no driver and no missing value.
        let mut required = Ok(());
        let mut inherited = Map::new();
        for key in fixed_keys() {
            let Some(current) = settings.resolved.effective(key) else {
                continue;
            };
            if current.layer != SettingsLayer::Default {
                continue;
            }
            match recorded.fixed.get(key.name) {
                Some(SavedFixed::Masked(_)) if required.is_ok() => {
                    required = Err(SettingsError::NotApplicable {
                        key: key.name.to_owned(),
                        layer: SettingsLayer::Run,
                        fix: format!("supply `{}` again because the Run kept it masked", key.name),
                    });
                }
                Some(SavedFixed::Value(value)) if current.value != *value => {
                    inherited.insert(key.name.to_owned(), value.clone());
                }
                _ => {}
            }
        }
        if !inherited.is_empty() {
            // A Checkpoint can supply Run values, never grant itself the
            // authority of the machine's configuration or Operator policy.
            let mut values = Values::read(SettingsLayer::Run, &inherited, self.0.product)?
                .from_origin(RunOrigin::Settings);
            if acting_for_model {
                values = values.from_model();
            }
            settings.resolved.apply_run_values(&values)?;
        }
        Ok((settings, required))
    }

    async fn open_under(
        &self,
        opening: Opening,
        recipe_identity: Option<RunRecipe>,
        host: HostDefaults,
    ) -> Result<(RunSettings, MachineLayers), SettingsError> {
        let (machine, opened_snapshot_read) = self.machine_with_read().await?;
        let engine = self.0.product;
        let mut project = match &opening.project {
            Some(project) => Values::read(
                SettingsLayer::ProjectConfiguration,
                &project.settings,
                engine,
            )?,
            None => Values::default(),
        };
        let mut recipe = match &opening.recipe {
            Some(manifest) => Some(Recipe::read(manifest, engine)?),
            None => recipe_identity
                .as_ref()
                .map(|identity| Recipe::from_identity(identity, engine))
                .transpose()?,
        };
        let registered = Values::read(SettingsLayer::Run, &opening.registered, engine)?;
        let mut connection =
            Values::read(SettingsLayer::Run, &opening.connection_settings, engine)?;
        let mut run = Values::read(SettingsLayer::Run, &opening.settings, engine)?;
        if let Some(origin) = opening.origin {
            connection = connection.from_origin(origin);
            run = run.from_origin(origin);
        }
        if opening.connection_acting_for_model {
            connection = connection.from_model();
        }
        if opening.acting_for_model {
            // The Client sends the project configuration and any inline
            // Recipe manifest it supplies, so a model gets no higher
            // authority there than in the run layer (ADR 0092).
            project = project.from_model();
            recipe = recipe.map(Recipe::for_model);
            run = run.from_model();
        }
        if opening.exposed {
            project = project.with_run_authority();
        }
        let group_member = machine.group_member_values();
        let run_product = recipe
            .as_ref()
            .map(Recipe::product)
            .or(opening.run)
            .unwrap_or(engine);
        let layers = Layers {
            host: machine.defaults_under(host),
            operator_policy: machine.operator_policy.clone(),
            user_configuration: machine.user_configuration.clone(),
            group_member,
            project_configuration: project,
            recipe,
            registered,
            connection,
            run,
        };
        let mut resolved = resolve(&layers, engine, run_product)
            .and_then(|resolved| resolved.refuse_unbuilt().map(|()| resolved))
            .map_err(|error| self.0.files.named_in(error))?;
        if opening.exposed {
            resolved = resolved.opened_on_an_exposed_daemon();
        }
        Ok((
            RunSettings {
                resolved,
                project: opening.project,
                snapshot: self.0.snapshot.kept.subscribe(),
                opened_snapshot_read,
            },
            machine,
        ))
    }
}

/// One Run's resolved settings, resolved when it opens, with a handle to the
/// engine's settings snapshot so a tightened Operator policy cap reaches the
/// running Run at its next admission point without reading any file
/// (ADRs 0031 and 0140).
#[derive(Clone)]
pub struct RunSettings {
    resolved: Resolved,
    project: Option<ProjectSettings>,
    snapshot: tokio::sync::watch::Receiver<Kept>,
    opened_snapshot_read: u64,
}

impl RunSettings {
    /// What the Run opened with.
    pub fn resolved(&self) -> &Resolved {
        &self.resolved
    }

    /// Monotonic read number of the engine's settings snapshot that this Run
    /// opened under. Callers initialize their tracked snapshot read from this
    /// value so Operator policy caps tightened between [`Settings::open`] and
    /// admission loop entry are never skipped (ADRs 0031 and 0140).
    #[must_use]
    pub fn opened_snapshot_read(&self) -> u64 {
        self.opened_snapshot_read
    }

    /// Monotonic read number of the engine's settings snapshot as it stands
    /// now, reading no file. Callers compare this against the last number they
    /// applied before calling [`Self::apply_snapshot_caps`].
    #[must_use]
    pub fn snapshot_read(&self) -> u64 {
        self.snapshot.borrow().read
    }

    /// Applies any Operator policy caps tightened in the engine's current
    /// settings snapshot downward-only onto `current`, reading no file
    /// (ADRs 0031 and 0140). Returns `None` when nothing tightens.
    #[must_use]
    pub fn apply_snapshot_caps(&self, current: &Resolved) -> Option<Resolved> {
        let kept = self.snapshot.borrow();
        let machine = kept.machine.as_ref()?;
        let layers = machine.layers().ok()?;
        current.with_tightened_caps(&layers.operator_policy.cap)
    }

    /// Records a setting inherited from a higher scope (such as a Connection's
    /// `sinks` on a Collie Run) as unapplied so `config.explain` shows it
    /// inactive (ADR 0103).
    pub(crate) fn with_unapplied(mut self, entries: Vec<(&'static str, Value, Product)>) -> Self {
        for (key, value, product) in entries {
            self.resolved.add_unapplied(
                key,
                Unapplied {
                    value,
                    layer: SettingsLayer::Run,
                    product,
                },
            );
        }
        self
    }

    /// The path of the project configuration the Run opened with, when it
    /// sets `key`, nested as its file nests it.
    pub fn project_setting(&self, key: &str) -> Option<&str> {
        let project = self.project.as_ref()?;
        nested(&project.settings, key).map(|_| project.path.as_str())
    }
}

/// The value of `key` in `settings`, nested as a file nests it, or written
/// whole as one dotted key.
pub fn nested<'a>(settings: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if let Some(value) = settings.get(key) {
        return Some(value);
    }
    let mut segments = key.split('.');
    let mut value = settings.get(segments.next()?)?;
    for segment in segments {
        value = value.get(segment)?;
    }
    Some(value)
}
