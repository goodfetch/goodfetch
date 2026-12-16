//! The version of the Clean-up rules each Run holds to (ADR 0047): chosen
//! before a new Run starts, by `clean_up.update` and `clean_up.version`,
//! from the embedded part or the Filter lists' own URLs ([`upstream`]), or,
//! for a version `clean_up.version` pins by its digest, the daily channel
//! ([`daily`]); its digest recorded in run state, which a resume keeps,
//! fetching a version this machine lacks where `clean_up.version` names it
//! or the daily channel is configured; named in the Run trace's Provenance
//! with its date and the release that applied it; and warned of in the Run
//! report when it is older than 14 days, or is not the one the settings
//! asked for. A version this release does not embed is kept in the Browser
//! cache as an artifact of kind `clean_up_rules`, its build the digest of
//! its files, held there while a Run holds to it, and compiled on this
//! machine as a Run whose settings turn a Filter list on starts, or when a
//! page first needs it; the embedded part's three lists load side by side,
//! each on a blocking task of its own. Each loaded version is shared by the
//! Runs that hold to it, and the engine keeps the [`KEPT_VERSIONS`] it
//! used last once none does, so the next Run on one of them compiles
//! nothing again; an older one goes. Every fetch at a start or
//! a resume ends within `clean_up.fetch_timeout`.
//!
//! What the engine cannot do yet is refused when the Run starts, never
//! ignored (ADR 0083): `clean_up.update = daily`, whose versions are used
//! only once the channel's signature is checked (ADR 0033's verifier).
//!
//! This release pins no full set (#207 pins the first), so `release` holds
//! to the embedded part.
//!
//! Size: one concern — the lifecycle of Clean-up rules versions and their
//! attached `filter_lists.extra` sets held by live Runs (selection at
//! start/resume, Browser-cache artifact holding, compilation sharing, and
//! Safe-point version switching under `clean_up.follow_latest`).
#![expect(
    clippy::disallowed_methods,
    reason = "a version's files are read on the tasks module's blocking policy, never on an async worker"
)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use crate::sync::{Mutex, MutexGuard};

use futures_util::StreamExt as _;
use goodfetch_clean_up_rules::list::List;
use goodfetch_clean_up_rules::rules::{
    EMBEDDED_DIGEST, EMBEDDED_MANIFEST, EMBEDDED_UNBREAK, EmbeddedList, ExtraLists, FilterLists,
    ListTexts, LoadError,
};
use goodfetch_engine::CallError;
use goodfetch_engine::browser_cache::{BrowserCache, CacheLocation, HeldArtifact, VerifyMode};
use goodfetch_engine::clock::{self, Clock};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::home::Home;
use goodfetch_engine::pinned_download::{Digest, Fetching};
use goodfetch_engine::response_limits::{JsonFailure, Limits, parse_json};
use goodfetch_engine::rule_sources::{self, Fetched, SourceFailure};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::{RunState, run_row};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{
    Answering, Chosen, CleanUpVersions, Fallback, Holding, ReportWarnings, RulesContext, RunParts,
    Switched,
};
use goodfetch_engine::settings::{Resolved, RunSettings, get_or_default};
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::clean_up_rules::{
    CleanUpRulesManifest, CleanUpRulesSwitch, MANIFEST_FILE, RulesSource,
};
use goodfetch_protocol::formats::{CLEAN_UP_RULES, Compatibility};
use goodfetch_protocol::run::warning::{CLEAN_UP_RULES_FALLBACK, CLEAN_UP_RULES_STALE};
use goodfetch_protocol::run::{RunId, RunKind, RunWarning};
use goodfetch_protocol::settings::{
    CLEAN_UP_CHANNEL, CLEAN_UP_FETCH_TIMEOUT, CLEAN_UP_LISTS, CLEAN_UP_UPDATE, CLEAN_UP_VERSION,
    SettingsLayer, UPSTREAM_LISTS,
};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::trace;

mod daily;
mod extra;
mod failures;
mod unbuilt;
mod upstream;

pub(crate) use self::extra::scriptlets_allowed;
pub(crate) use self::failures::Unobtained;
use self::failures::{fallback, refusal};
use self::unbuilt::refuse_unbuilt;

/// How old a version may be before its Run's report warns (ADR 0047).
const STALE_AFTER: Duration = Duration::from_hours(14 * 24);

/// The most bytes one file of a version may hold.
const FILE_LIMIT: usize = 64 * 1024 * 1024;

/// How many loaded versions the engine keeps once no Run holds them, the
/// most recently used: the next Run on one of them reuses its Filter lists
/// rather than compiling them again. Two covers a switch of version, Runs
/// on the old one ending while Runs on the new one start, and the embedded
/// part a fallback holds beside a fetched version.
const KEPT_VERSIONS: usize = 2;

/// Minimum elapsed clock time between Safe-point `clean_up.follow_latest`
/// disk/upstream refresh checks for the same Run, preventing blocking disk I/O
/// on every idle turn (ADR 0139).
const REFRESH_CHECK_INTERVAL: jiff::SignedDuration = jiff::SignedDuration::from_secs(60);

/// The file a version's sources keep their state in, in the per-major
/// folder of Goodfetch home: the newest version fetched from the lists'
/// authors, and the URLs it came from.
const STATE_FILE: &str = "clean-up-rules.json";

/// Callback invoked when a live Run adopts a newer Clean-up rules version at
/// a Safe point, dropping its `filter_lists.host_cache` entries and cached
/// served cosmetic rules (spec #2164 story 11, #1873).
pub(crate) type OnSwitch = Arc<dyn Fn(&RunId) + Send + Sync>;

/// The engine's versions of the Clean-up rules: those loaded, by digest,
/// and the version each live Run holds to.
pub(crate) struct Versions {
    /// Itself, for the loads it starts on a Run's tasks.
    this: Weak<Versions>,
    /// Whether a Run's own settings turn a Filter list on, so that its
    /// lists start loading as it starts: the interception's choice.
    needs_lists: fn(&RunIdentity) -> bool,
    home: OnceLock<Home>,
    /// Each version loaded or loading, by digest: the loads of one digest
    /// wait on its cell, never on a lock held while it compiles; a load that
    /// failed keeps its failure there for the loads that waited on it.
    loaded: Mutex<BTreeMap<String, Arc<Loaded>>>,
    /// The versions used last, newest first, at most [`KEPT_VERSIONS`]:
    /// each stays loaded once no Run holds it, for the next Run.
    kept: Mutex<VecDeque<(String, Arc<FilterLists>)>>,
    holding: Mutex<BTreeMap<RunId, Held>>,
    /// Extra Filter lists fetched during `choose_version`, awaiting `record`.
    pending_extra: Mutex<BTreeMap<(Vec<String>, SettingsLayer), extra::FetchedExtra>>,
    /// Compiled `filter_lists.extra` sets, by their content digest.
    loaded_extra: Mutex<BTreeMap<String, Arc<OnceCell<Arc<ExtraLists>>>>>,
    /// The fetches of the Filter lists from their authors' URLs.
    upstream: upstream::Fetches,
    /// Called when a live Run switches to a newer Clean-up rules version at
    /// a Safe point, to drop its `filter_lists.host_cache` entries and cached
    /// served cosmetic rules (spec #2164 story 11, #1873).
    on_switch: Option<OnSwitch>,
}

/// One version's load: the version once loaded, while a Run holds it or
/// the engine keeps it, or why it did not load.
type Loaded = OnceCell<Result<Weak<FilterLists>, Unobtained>>;

/// The version one live Run holds to: its digest, and its files, held in
/// the Browser cache so no clean-up removes them while the Run lives.
struct Held {
    /// Cancelled once the Run ends.
    live: CancellationToken,
    digest: String,
    artifact: Option<Arc<HeldArtifact>>,
    extra: Option<extra::FetchedExtra>,
    last_refresh_check: Option<jiff::Timestamp>,
}

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// The Filter lists of the version a Run holds to, loaded, and its digest,
/// which names that version wherever a Run records what its rules did.
#[derive(Clone)]
pub(crate) struct HeldLists {
    pub(crate) digest: String,
    pub(crate) lists: Arc<FilterLists>,
    /// The layer that configured `filter_lists.extra`, when non-empty.
    pub(crate) extra_layer: Option<SettingsLayer>,
}

/// What loading a live Run's Filter lists uses of it (ADR 0145): its
/// identity; its state, which records the digest it holds to; its Run
/// trace, whose Provenance records a fallback; and its report's warnings.
/// Cloning it is four reference counts.
#[derive(Clone)]
pub(crate) struct ListsRun {
    pub(crate) identity: RunIdentity,
    pub(crate) state: RunState,
    pub(crate) trace: RunTrace,
    pub(crate) warnings: ReportWarnings,
}

impl ListsRun {
    /// What loading `run`'s Filter lists uses of it.
    pub(crate) fn of(run: &RunParts) -> Self {
        Self {
            identity: run.identity.clone(),
            state: run.state.clone(),
            trace: run.trace.clone(),
            warnings: run.warnings.clone(),
        }
    }
}

/// One version of the Clean-up rules: its digest and its manifest.
#[derive(Clone, Debug)]
pub(crate) struct Version {
    pub(crate) digest: String,
    pub(crate) manifest: CleanUpRulesManifest,
}

impl Version {
    /// The embedded part.
    fn embedded() -> Self {
        Self {
            digest: EMBEDDED_DIGEST.to_owned(),
            manifest: serde_json::from_str(EMBEDDED_MANIFEST)
                .expect("invariant: the clean-up crate carries a manifest of this format"),
        }
    }

    /// Whether it is past its expiry at `now`.
    fn expired(&self, now: jiff::Timestamp) -> bool {
        self.manifest
            .expires_at
            .is_some_and(|expires_at| expires_at <= SystemTime::from(now))
    }

    /// Whether it is older than [`STALE_AFTER`] at `now`, which its Run's
    /// report warns of.
    fn stale(&self, now: jiff::Timestamp) -> bool {
        self.manifest
            .published_at
            .checked_add(STALE_AFTER)
            .is_some_and(|stale_from| stale_from <= SystemTime::from(now))
    }
}

/// Where a new Run's Clean-up rules come from, as `clean_up.update` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Update {
    Release,
    Daily,
    Upstream,
}

/// What a Run's settings ask of the Clean-up rules.
struct Asked {
    /// `clean_up.update`.
    update: Update,
    /// `clean_up.version`, when set, and the layer that set it.
    version: Option<(String, SettingsLayer)>,
    /// `clean_up.fetch_timeout`.
    timeout: Duration,
}

impl Asked {
    fn of(settings: Option<&Resolved>) -> Self {
        let update = match get_or_default::<&str>(settings, &CLEAN_UP_UPDATE) {
            "daily" => Update::Daily,
            "upstream" => Update::Upstream,
            // The setting's own validation lets only its three choices in.
            _ => Update::Release,
        };
        let version = settings
            .and_then(|settings| settings.effective(&CLEAN_UP_VERSION))
            .and_then(|effective| Some((effective.value.as_str()?.to_owned(), effective.layer)));
        Self {
            update,
            version,
            timeout: get_or_default(settings, &CLEAN_UP_FETCH_TIMEOUT),
        }
    }

    /// The digest `clean_up.version` names, when set.
    fn digest(&self) -> Option<&str> {
        self.version.as_ref().map(|(digest, _)| digest.as_str())
    }
}

/// Where the versions this release does not embed are kept: the Browser
/// cache, read and written through the owner of their blocking work.
pub(crate) struct Kept {
    cache: BrowserCache,
    owner: TaskOwner,
}

impl Kept {
    /// The versions kept in the Browser cache of `home`, verified according to
    /// `verify` (`browser_cache.verify`).
    fn in_home(home: &Home, owner: TaskOwner, verify: VerifyMode) -> Self {
        Self {
            cache: BrowserCache::new(
                &CacheLocation::new(home.root(), home.browsers_path().map(Path::to_path_buf)),
                owner.blocking_threads(),
            )
            .with_verify(verify),
            owner,
        }
    }

    /// The version `files` hold, kept as an artifact of `source`'s name,
    /// and held.
    pub(crate) async fn keep(
        &self,
        source: RulesSource,
        files: Vec<(String, Vec<u8>)>,
        now: jiff::Timestamp,
    ) -> Result<(Version, HeldArtifact), Unobtained> {
        let manifest = readable_manifest(&files)?;
        let cache = self.cache.clone();
        let (digest, held) = self
            .owner
            .blocking(move || cache.keep(ArtifactKind::CleanUpRules, source.as_str(), &files, now))
            .await
            .map_err(|error| Unobtained::NotKept(error.to_string()))?;
        Ok((
            Version {
                digest: digest.to_string(),
                manifest,
            },
            held,
        ))
    }

    /// Keeps `filter_lists.extra` files in the Browser cache and returns
    /// their content digest and held artifact.
    pub(crate) async fn keep_extra(
        &self,
        files: Vec<(String, Vec<u8>)>,
        now: jiff::Timestamp,
    ) -> Result<(String, HeldArtifact), Unobtained> {
        let cache = self.cache.clone();
        let (digest, held) = self
            .owner
            .blocking(move || cache.keep(ArtifactKind::CleanUpRules, "extra", &files, now))
            .await
            .map_err(|error| Unobtained::NotKept(error.to_string()))?;
        Ok((digest.to_string(), held))
    }

    /// Runs blocking filesystem work on this cache's task owner.
    pub(crate) async fn blocking<F, T>(&self, work: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.owner.blocking(work).await
    }

    /// The version of `digest` the cache holds, whatever its source, held.
    pub(crate) async fn cached(
        &self,
        digest: &str,
        now: jiff::Timestamp,
    ) -> Option<(Version, HeldArtifact)> {
        let parsed: Digest = digest.parse().ok()?;
        let cache = self.cache.clone();
        let found = self
            .owner
            .blocking(move || {
                [
                    RulesSource::Daily,
                    RulesSource::Upstream,
                    RulesSource::Release,
                ]
                .into_iter()
                .find_map(|source| {
                    let id = ArtifactId {
                        kind: ArtifactKind::CleanUpRules,
                        name: source.as_str().to_owned(),
                        build: parsed.hex(),
                    };
                    let held = cache.find(&id, parsed, now).ok()??;
                    let bytes = std::fs::read(held.files().join(MANIFEST_FILE)).ok()?;
                    Some((manifest_of(&bytes).ok()?, held))
                })
            })
            .await;
        found.map(|(manifest, held)| {
            (
                Version {
                    digest: digest.to_owned(),
                    manifest,
                },
                held,
            )
        })
    }
}

/// Where versions come from and are kept, under one Run's settings.
pub(crate) struct Sources {
    /// What a fetch may do: `egress.offline`, `network.resolve`,
    /// `egress.no_private_endpoints`, and the certificate authorities
    /// `tls.trusted_cas` lists for each source's own domain.
    fetching: Fetching,
    /// Where the versions are kept.
    kept: Kept,
    /// The sources' state file.
    state: PathBuf,
    /// The daily channel's repository, `host[:port]/path`.
    channel: String,
    /// The URL of each Filter list `upstream` fetches, by list.
    lists: BTreeMap<String, String>,
    /// `network.max_json_depth`, for the daily channel's manifest and token.
    limits: Limits,
}

impl Sources {
    /// The sources under `context`'s settings.
    async fn of(context: &RulesContext<'_>) -> Self {
        let settings = context.settings.map(RunSettings::resolved);
        let owner = context.owner.child();
        let channel = get_or_default::<&str>(settings, &CLEAN_UP_CHANNEL).to_owned();
        let mut lists: BTreeMap<String, String> = UPSTREAM_LISTS
            .iter()
            .map(|(list, url)| ((*list).to_owned(), (*url).to_owned()))
            .collect();
        if let Some(named) =
            settings.and_then(|settings| settings.value(&CLEAN_UP_LISTS).as_object())
        {
            for (list, url) in named {
                if let Some(url) = url.as_str() {
                    lists.insert(list.clone(), url.to_owned());
                }
            }
        }
        let fetching = match settings {
            Some(settings) => {
                Fetching::of(settings, context.clock, &owner, Some(context.secrets)).await
            }
            None => Fetching::new(context.clock),
        };
        let verify = settings.map_or(VerifyMode::Changed, |resolved| {
            VerifyMode::of(resolved.get(&goodfetch_protocol::browser_cache::VERIFY))
        });
        Self {
            fetching,
            kept: Kept::in_home(context.home, owner, verify),
            state: context
                .home
                .per_major(context.product_version)
                .join(STATE_FILE),
            channel,
            lists,
            limits: Limits::of_run(context.settings),
        }
    }

    /// Runs blocking filesystem work on this source's cache owner.
    pub(crate) async fn blocking<F, T>(&self, work: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.kept.blocking(work).await
    }

    /// Stores `files` as a version of `source` in the cache.
    pub(crate) async fn keep(
        &self,
        source: RulesSource,
        files: Vec<(String, Vec<u8>)>,
        now: jiff::Timestamp,
    ) -> Result<(Version, HeldArtifact), Unobtained> {
        self.kept.keep(source, files, now).await
    }

    /// Stores `filter_lists.extra` files in the cache.
    pub(crate) async fn keep_extra(
        &self,
        files: Vec<(String, Vec<u8>)>,
        now: jiff::Timestamp,
    ) -> Result<(String, HeldArtifact), Unobtained> {
        self.kept.keep_extra(files, now).await
    }

    /// Looks up a cached version by `digest`.
    pub(crate) async fn cached(
        &self,
        digest: &str,
        now: jiff::Timestamp,
    ) -> Option<(Version, HeldArtifact)> {
        self.kept.cached(digest, now).await
    }

    /// The registry host of `clean_up.channel`.
    pub(crate) fn daily_registry(&self) -> &str {
        self.channel
            .split_once('/')
            .map_or(self.channel.as_str(), |(registry, _)| registry)
    }

    /// Splits `clean_up.channel` into `(registry, repository)`.
    pub(crate) fn daily_channel_parts(&self) -> Result<(&str, &str), Unobtained> {
        self.channel.split_once('/').ok_or_else(|| {
            Unobtained::Unreadable(
                "`clean_up.channel` names no repository `host[:port]/path`".to_owned(),
            )
        })
    }

    /// Parses JSON under this Run's response limits.
    pub(crate) fn parse_json(&self, url: &str, body: &[u8]) -> Result<Value, JsonFailure> {
        parse_json(url, body, &self.limits)
    }

    /// Fetches a Clean-up rules source URL under this Run's fetch policy.
    pub(crate) async fn get_source(
        &self,
        url: &str,
        headers: &[(&str, String)],
        limit: usize,
    ) -> Result<Fetched, Unobtained> {
        rule_sources::get(url, headers, &self.fetching, limit)
            .await
            .map_err(|failure| Unobtained::of(failure, &self.fetching))
    }

    /// Fetches a `filter_lists.extra` URL under this Run's fetch and page policies.
    pub(crate) async fn get_extra_source(
        &self,
        url: &str,
        page_policy: Option<&Policy>,
        limit: usize,
    ) -> Result<Result<Fetched, CallError>, Unobtained> {
        match rule_sources::get_extra(url, &self.fetching, page_policy, limit).await {
            Ok(answer) => Ok(Ok(answer)),
            Err(SourceFailure::Refused(refused)) => Ok(Err(refused.error())),
            Err(failure) => Err(Unobtained::of(failure, &self.fetching)),
        }
    }

    /// Stable deduplication key for in-flight upstream fetches sharing the same
    /// list URLs and fetch policy.
    pub(crate) fn upstream_flight_key(&self) -> String {
        json!({ "lists": self.lists, "fetching": format!("{:?}", self.fetching) }).to_string()
    }

    /// Whether `state` records upstream lists matching this Run's configured URLs.
    pub(crate) fn upstream_matches(&self, state: &Value) -> bool {
        state["upstream"]["lists"] == json!(self.lists)
    }

    /// Persists `digest` and the current upstream list URLs into the sources' state file.
    pub(crate) async fn record_upstream(&self, digest: &str) {
        let mut state = self.read_state().await;
        state["upstream"] = json!({ "version": digest, "lists": self.lists });
        self.write_state(state).await;
    }

    /// Looks up the configured upstream URL for `list`.
    pub(crate) fn upstream_list_url(&self, list: &str) -> Result<&str, Unobtained> {
        self.lists.get(list).map(String::as_str).ok_or_else(|| {
            Unobtained::Unreadable(format!(
                "`clean_up.lists` names no URL for the `{list}` Filter list"
            ))
        })
    }

    /// The sources' state, as last written; an empty one when it does not
    /// read, so the sources fetch again.
    pub(crate) async fn read_state(&self) -> Value {
        let path = self.state.clone();
        let read = self.kept.blocking(move || std::fs::read(path)).await;
        match read.map(|bytes| serde_json::from_slice::<Value>(&bytes)) {
            Ok(Ok(state)) => state,
            Ok(Err(error)) => {
                tracing::warn!(%error, "the Clean-up rules' sources' state does not read: they fetch again");
                json!({})
            }
            Err(_) => json!({}),
        }
    }

    /// Writes the sources' state through a partial file, synced, then
    /// renamed over the last one, so a write cut short leaves the last
    /// state whole; a state that cannot be written is logged, and the next
    /// start fetches again.
    pub(crate) async fn write_state(&self, state: Value) {
        let path = self.state.clone();
        let written = self
            .kept
            .blocking(move || replace(&path, state.to_string().as_bytes()))
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "the Clean-up rules' sources cannot record their state");
        }
    }
}

/// Replaces `path`'s content with `bytes`: written to a hidden partial file
/// beside it, synced, renamed over it, and its folder synced.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(folder)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let partial = folder.join(format!(".{name}.partial"));
    let mut file = std::fs::File::create(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&partial, path)?;
    if let Ok(folder) = std::fs::File::open(folder) {
        let _ = folder.sync_all();
    }
    Ok(())
}

/// The `manifest.json` of a version of the Clean-up rules, as the engine
/// writes it for the lists it fetched itself (ADR 0047): the format's
/// writer, which the Compatibility corpus's `clean-up-rules` set runs.
pub fn manifest_file(manifest: &CleanUpRulesManifest) -> Vec<u8> {
    let mut file = serde_json::to_vec_pretty(manifest)
        .expect("invariant: a manifest, of strings and times, always encodes");
    file.push(b'\n');
    file
}

/// `bytes` read as a manifest this engine reads (ADR 0030's
/// newest-readable rule): one of another format version is skipped.
fn manifest_of(bytes: &[u8]) -> Result<CleanUpRulesManifest, Unobtained> {
    let header: Value = serde_json::from_slice(bytes)
        .map_err(|error| Unobtained::Unreadable(format!("has no manifest: {error}")))?;
    let found = header["format_version"]
        .as_str()
        .and_then(|version| version.parse().ok())
        .ok_or_else(|| {
            Unobtained::Unreadable("has a manifest without its format version".to_owned())
        })?;
    if CLEAN_UP_RULES
        .rule
        .compatibility(CLEAN_UP_RULES.version, found)
        != Compatibility::Compatible
    {
        return Err(Unobtained::Unreadable(format!(
            "has a manifest of format {found}, which this engine, reading {}, skips",
            CLEAN_UP_RULES.version
        )));
    }
    serde_json::from_value(header).map_err(|error| {
        Unobtained::Unreadable(format!("has a manifest that does not read: {error}"))
    })
}

/// The manifest of the version `files` hold, which must name a file of
/// each list it holds.
fn readable_manifest(files: &[(String, Vec<u8>)]) -> Result<CleanUpRulesManifest, Unobtained> {
    let (_, bytes) = files
        .iter()
        .find(|(path, _)| path == MANIFEST_FILE)
        .ok_or_else(|| Unobtained::Unreadable("has no manifest".to_owned()))?;
    let manifest = manifest_of(bytes)?;
    for (list, file) in manifest.lists.files() {
        if !files.iter().any(|(path, _)| path == file) {
            return Err(Unobtained::Unreadable(format!(
                "names `{file}` for its `{list}` list, which it lacks"
            )));
        }
    }
    Ok(manifest)
}

/// Wall time now on `clock`.
fn now_of(clock: Clock) -> jiff::Timestamp {
    clock.timestamp()
}

/// `fetching`, ended as [`Unobtained::TimedOut`] once `limit` passed on
/// `clock`.
async fn within<T>(
    clock: Clock,
    limit: Duration,
    fetching: impl Future<Output = Result<T, Unobtained>>,
) -> Result<T, Unobtained> {
    tokio::select! {
        fetched = fetching => fetched,
        () = clock.sleep(limit) => Err(Unobtained::TimedOut(limit)),
    }
}

impl Versions {
    /// The engine's versions, none loaded yet, which start loading a
    /// Run's lists as it starts when `needs_lists` says its settings turn
    /// one on.
    pub(crate) fn new(needs_lists: fn(&RunIdentity) -> bool) -> Arc<Self> {
        Self::build(needs_lists, None)
    }

    /// As [`Versions::new`], notifying `on_switch` whenever a live Run
    /// switches to a newer Clean-up rules version at a Safe point.
    pub(crate) fn with_on_switch(
        needs_lists: fn(&RunIdentity) -> bool,
        on_switch: OnSwitch,
    ) -> Arc<Self> {
        Self::build(needs_lists, Some(on_switch))
    }

    fn build(needs_lists: fn(&RunIdentity) -> bool, on_switch: Option<OnSwitch>) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: Weak::clone(this),
            needs_lists,
            home: OnceLock::new(),
            loaded: Mutex::default(),
            kept: Mutex::default(),
            holding: Mutex::default(),
            pending_extra: Mutex::default(),
            loaded_extra: Mutex::default(),
            upstream: upstream::Fetches::default(),
            on_switch,
        })
    }

    /// The Goodfetch home, kept from the first start or resume.
    fn remember(&self, home: &Home) {
        let _ = self.home.set(home.clone());
    }

    /// The version a new Run starting under `context` holds to.
    async fn choose_version(&self, context: RulesContext<'_>) -> Result<Chosen, CallError> {
        self.remember(context.home);
        let resolved = context.settings.map(RunSettings::resolved);
        refuse_unbuilt(resolved)?;
        let asked = Asked::of(resolved);
        let now = now_of(context.clock);
        let chosen = if let Some((digest, layer)) = &asked.version {
            let sources = Sources::of(&context).await;
            let obtained = within(
                context.clock,
                asked.timeout,
                obtain(digest, &asked, true, &sources, now),
            )
            .await;
            match obtained {
                Ok((version, _)) => Chosen {
                    digest: version.digest,
                    published_at: Some(version.manifest.published_at),
                    fallback: None,
                },
                Err(failure) => return Err(refusal((digest, *layer), &failure, &context)),
            }
        } else {
            let embedded_version = Version::embedded();
            let embedded = Chosen {
                digest: embedded_version.digest,
                published_at: Some(embedded_version.manifest.published_at),
                fallback: None,
            };
            match asked.update {
                Update::Upstream => {
                    let sources = Sources::of(&context).await;
                    let newest = self
                        .upstream
                        .newest(&sources, now, context.clock, asked.timeout)
                        .await;
                    match newest {
                        Ok(version) => Chosen {
                            digest: version.digest,
                            published_at: Some(version.manifest.published_at),
                            fallback: None,
                        },
                        Err(failure) => Chosen {
                            fallback: Some(fallback(
                                "the Filter lists from their authors",
                                &failure,
                            )),
                            ..embedded
                        },
                    }
                }
                // Refused above until the channel's signature is checked.
                Update::Daily | Update::Release => embedded,
            }
        };
        if let Some(extra_asked) = extra::asked(resolved) {
            let sources = Sources::of(&context).await;
            let fetched = extra::fetch(&extra_asked, resolved, &sources, &context, now).await?;
            lock(&self.pending_extra).insert((extra_asked.entries, extra_asked.layer), fetched);
        }
        Ok(chosen)
    }

    /// Claims the extra Filter lists fetched in `choose_version` for this Run,
    /// or fetches them on resume.
    async fn claim_extra(
        &self,
        resolved: Option<&Resolved>,
        context: &RulesContext<'_>,
        now: jiff::Timestamp,
    ) -> Option<extra::FetchedExtra> {
        let asked = extra::asked(resolved)?;
        let key = (asked.entries.clone(), asked.layer);
        if let Some(fetched) = lock(&self.pending_extra).get(&key).cloned() {
            return Some(fetched);
        }
        let sources = Sources::of(context).await;
        match extra::fetch(&asked, resolved, &sources, context, now).await {
            Ok(fetched) => Some(fetched),
            Err(error) => {
                tracing::warn!(%error, "the Run's `filter_lists.extra` could not be loaded on resume");
                None
            }
        }
    }

    /// Records the version `run` holds to once it started or resumed, and
    /// holds its files in the Browser cache while the Run lives.
    async fn record(&self, run: &ListsRun, holding: Holding, context: RulesContext<'_>) {
        self.remember(context.home);
        let Some(recorded) = recorded_digest(run).await else {
            return;
        };
        let asked = Asked::of(context.settings.map(RunSettings::resolved));
        let now = now_of(context.clock);
        let resumed = holding == Holding::Resumed;
        let obtained = match holding {
            Holding::Started { fallback } => known(&recorded, &context, now)
                .await
                .map(|(version, artifact)| (version, artifact, fallback))
                .ok_or(Unobtained::NotHere),
            Holding::Resumed => {
                let sources = Sources::of(&context).await;
                let explicit = asked.digest() == Some(recorded.as_str());
                within(
                    context.clock,
                    asked.timeout,
                    obtain(&recorded, &asked, explicit, &sources, now),
                )
                .await
                .map(|(version, artifact)| (version, artifact, None))
            }
        };
        let (version, artifact, fallback) = match obtained {
            Ok(obtained) => obtained,
            Err(failure) => {
                let fallback = fallback(
                    &format!("the Run's recorded Clean-up rules, {recorded},"),
                    &failure,
                );
                (Version::embedded(), None, Some(fallback))
            }
        };
        let extra = self
            .claim_extra(context.settings.map(RunSettings::resolved), &context, now)
            .await;
        self.hold(run, &version.digest, artifact, extra.clone());
        backfill_version_if_needed(run, &recorded, &version, resumed).await;
        // A program's pages all match the lists; a crawl's may read none of
        // them, so its crawl asks for them once it knows (#2573).
        if context.kind == RunKind::Collie {
            self.load_ahead(run);
        }
        let mut entry = json!({
            "action": "clean_up_rules",
            "digest": version.digest,
            "source": version.manifest.source,
            "published_at": clock::rfc3339(version.manifest.published_at),
            "applied_by": { "product": context.product, "product_version": context.product_version },
            "update": get_or_default::<&str>(
                context.settings.map(RunSettings::resolved),
                &CLEAN_UP_UPDATE,
            ),
            "resumed": resumed,
        });
        if let Some(extra) = &extra {
            entry["extra"] = json!({
                "digest": extra.digest,
                "sources": extra.entries,
                "layer": extra.layer,
            });
        }
        if let Some(fallback) = &fallback {
            entry["fallback"] = json!({ "reason": fallback.reason, "message": fallback.message });
            entry["recorded"] = json!(recorded);
        }
        trace::provenance(&run.trace, entry).await;
        if let Some(fallback) = fallback {
            warn_of(run, &fallback).await;
        }
        if version.stale(now) {
            let published = clock::rfc3339(version.manifest.published_at);
            let warning = RunWarning {
                code: CLEAN_UP_RULES_STALE.to_owned(),
                message: format!(
                    "The Run holds to Clean-up rules {} of {published}, older than 14 days.",
                    version.digest
                ),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            };
            if let Err(error) = run.warnings.warn_once(warning).await {
                tracing::warn!(%error, "the warning of the Run's Clean-up rules was not kept");
            }
        }
    }

    /// Checks, at a Safe point of `run` under `clean_up.follow_latest`,
    /// whether a newly published Clean-up rules version is available; when
    /// one is, adopts it, drops `filter_lists.host_cache` entries and cached
    /// served cosmetic rules, loads the new version's generic set, persists
    /// the switch in run state and Provenance, and returns what switched.
    async fn refresh_run(&self, run: &ListsRun, context: RulesContext<'_>) -> Option<Switched> {
        self.remember(context.home);
        let asked = Asked::of(context.settings.map(RunSettings::resolved));
        if asked.version.is_some() || asked.update != Update::Upstream {
            return None;
        }
        let now = now_of(context.clock);
        let current = self.begin_refresh_check(run, now).await?;
        let sources = Sources::of(&context).await;
        let newest = self
            .upstream
            .newest(&sources, now, context.clock, asked.timeout)
            .await
            .ok()?;
        if newest.digest == current {
            return None;
        }
        let artifact = sources
            .cached(&newest.digest, now)
            .await
            .map(|(_, held)| held);
        let existing_extra = lock(&self.holding)
            .get(run.identity.id())
            .and_then(|held| held.extra.clone());
        self.hold(run, &newest.digest, artifact, existing_extra);
        if let Some(held) = lock(&self.holding).get_mut(run.identity.id()) {
            held.last_refresh_check = Some(now);
        }
        if let Some(on_switch) = &self.on_switch {
            on_switch(run.identity.id());
        }
        if (self.needs_lists)(&run.identity) {
            let _ = self.lists(run).await;
        }
        let switched_at = SystemTime::from(now);
        let switch = CleanUpRulesSwitch {
            from_version: current,
            to_version: newest.digest.clone(),
            published_at: newest.manifest.published_at,
            switched_at,
        };
        let persisted = switch.clone();
        if let Err(error) = run
            .state
            .write(move |connection| {
                run_row::set_clean_up_version(
                    connection,
                    &persisted.to_version,
                    persisted.published_at,
                )?;
                run_row::record_clean_up_switch(connection, &persisted)
            })
            .await
        {
            tracing::warn!(%error, "the Run's Clean-up rules switch was not recorded");
        }
        let entry = json!({
            "action": "clean_up_rules",
            "digest": newest.digest,
            "switched_from": switch.from_version,
            "source": newest.manifest.source,
            "published_at": clock::rfc3339(newest.manifest.published_at),
            "applied_by": { "product": context.product, "product_version": context.product_version },
            "update": get_or_default::<&str>(
                context.settings.map(RunSettings::resolved),
                &CLEAN_UP_UPDATE,
            ),
            "resumed": false,
        });
        trace::provenance(&run.trace, entry).await;
        Some(Switched {
            from_version: switch.from_version,
            to_version: switch.to_version,
            published_at: switch.published_at,
            switched_at: switch.switched_at,
        })
    }

    /// Returns the Run's current digest if `REFRESH_CHECK_INTERVAL` has elapsed
    /// since its last refresh check, recording `now` on the Run's entry; returns
    /// `None` when throttled or when no digest is recorded.
    async fn begin_refresh_check(&self, run: &ListsRun, now: jiff::Timestamp) -> Option<String> {
        let existing = {
            let mut holding = lock(&self.holding);
            if let Some(held) = holding.get_mut(run.identity.id()) {
                if held
                    .last_refresh_check
                    .is_some_and(|at| now.duration_since(at) < REFRESH_CHECK_INTERVAL)
                {
                    return None;
                }
                held.last_refresh_check = Some(now);
                Some(held.digest.clone())
            } else {
                None
            }
        };
        if let Some(digest) = existing {
            return Some(digest);
        }
        let digest = recorded_digest(run).await?;
        let mut holding = lock(&self.holding);
        held_by(&mut holding, &run.identity, &digest, None, None);
        if let Some(held) = holding.get_mut(run.identity.id()) {
            held.last_refresh_check = Some(now);
        }
        Some(digest)
    }

    /// `run` holds to the version of `digest`, whose files `artifact` holds
    /// in the Browser cache, until it ends; the Runs that ended let theirs
    /// go.
    fn hold(
        &self,
        run: &ListsRun,
        digest: &str,
        artifact: Option<HeldArtifact>,
        extra: Option<extra::FetchedExtra>,
    ) {
        held_by(
            &mut lock(&self.holding),
            &run.identity,
            digest,
            artifact,
            extra,
        );
    }

    /// Starts loading the Filter lists `run` holds to on one of its tasks
    /// when its own settings turn one on, so that its first page finds them
    /// loaded, or loading, instead of starting the load (#2688). A Session
    /// that turns one on in a Run that turns them all off loads them on its
    /// first page.
    fn load_ahead(&self, run: &ListsRun) {
        if !(self.needs_lists)(&run.identity) {
            return;
        }
        let Some(versions) = self.this.upgrade() else {
            return;
        };
        let loading = run.clone();
        run.identity.owner().spawn(async move {
            drop(versions.lists(&loading).await);
        });
    }

    /// `run`, whose version of `digest` did not load, holds to the embedded
    /// part from now on; whether this call moved it there, which only one of
    /// the Run's pages that asked at once does.
    fn fall_back(&self, run: &ListsRun, digest: &str) -> bool {
        let mut holding = lock(&self.holding);
        if holding
            .get(run.identity.id())
            .is_some_and(|held| held.digest != digest)
        {
            return false;
        }
        let extra = holding
            .get(run.identity.id())
            .and_then(|held| held.extra.clone());
        held_by(&mut holding, &run.identity, EMBEDDED_DIGEST, None, extra);
        true
    }

    /// The Filter lists `run`'s pages match: the version it holds to,
    /// loaded once for every Run that holds to it, through its owner's
    /// blocking tasks; the embedded part, recorded in Provenance and warned
    /// of once, however many of its pages asked at once, when its files no
    /// longer read. Each comes with its digest.
    pub(crate) async fn lists(&self, run: &ListsRun) -> HeldLists {
        let owner = run.identity.owner();
        let held = lock(&self.holding).get(run.identity.id()).map(|held| {
            (
                held.digest.clone(),
                held.artifact.clone(),
                held.extra.clone(),
            )
        });
        let (digest, artifact, extra) = match held {
            Some(held) => held,
            None => (
                recorded_digest(run)
                    .await
                    .unwrap_or_else(|| EMBEDDED_DIGEST.to_owned()),
                None,
                None,
            ),
        };
        let (base_digest, base_lists) = self.load_base(run, &digest, artifact, owner).await;
        match extra {
            Some(extra) => {
                let compiled = self.compile_extra(&extra, owner).await;
                HeldLists {
                    digest: format!("{base_digest}+{}", extra.digest),
                    lists: Arc::new(base_lists.with_extra(compiled)),
                    extra_layer: Some(extra.layer),
                }
            }
            None => HeldLists {
                digest: base_digest,
                lists: base_lists,
                extra_layer: None,
            },
        }
    }

    async fn load_base(
        &self,
        run: &ListsRun,
        digest: &str,
        artifact: Option<Arc<HeldArtifact>>,
        owner: &TaskStarter,
    ) -> (String, Arc<FilterLists>) {
        if digest != EMBEDDED_DIGEST {
            let loading = || self.load(digest, artifact.clone(), run, owner);
            match self.loaded_once(digest, loading).await {
                Ok(lists) => return (digest.to_owned(), lists),
                Err(failure) if self.fall_back(run, digest) => {
                    let fallback =
                        fallback(&format!("the Run's Clean-up rules, {digest},"), &failure);
                    trace::provenance(
                        &run.trace,
                        json!({
                            "action": "clean_up_rules",
                            "digest": EMBEDDED_DIGEST,
                            "source": RulesSource::Embedded,
                            "recorded": digest,
                            "fallback": { "reason": fallback.reason, "message": fallback.message },
                        }),
                    )
                    .await;
                    warn_of(run, &fallback).await;
                }
                // Another of the Run's pages fell back and recorded it.
                Err(_) => {}
            }
        }
        let embedded = || async {
            Ok(embedded(owner).await.expect(
                "invariant: the build compiled the embedded Filter lists with this binary's own adblock",
            ))
        };
        let lists = self
            .loaded_once(EMBEDDED_DIGEST, embedded)
            .await
            .expect("invariant: the embedded part's loads never fail");
        (EMBEDDED_DIGEST.to_owned(), lists)
    }

    async fn compile_extra(
        &self,
        extra: &extra::FetchedExtra,
        owner: &TaskStarter,
    ) -> Arc<ExtraLists> {
        let cell = Arc::clone(
            lock(&self.loaded_extra)
                .entry(extra.digest.clone())
                .or_default(),
        );
        let texts = Arc::clone(&extra.texts);
        Arc::clone(
            cell.get_or_init(|| async move {
                owner
                    .blocking(move || {
                        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                        Arc::new(ExtraLists::compile(&refs, EMBEDDED_UNBREAK))
                    })
                    .await
            })
            .await,
        )
    }

    /// The version of `digest`, loaded by `load` unless a Run still holds
    /// it loaded or the engine kept it: the loads of one digest run one at a
    /// time on its cell, so each version is compiled once for every Run that
    /// holds to it, and once for the Runs after while it is among the
    /// [`KEPT_VERSIONS`] used last; a load that failed fails the loads that
    /// waited on it with it, and leaves the next to try again.
    async fn loaded_once<Load, Loading>(
        &self,
        digest: &str,
        load: Load,
    ) -> Result<Arc<FilterLists>, Unobtained>
    where
        Load: Fn() -> Loading,
        Loading: Future<Output = Result<FilterLists, Unobtained>>,
    {
        loop {
            let cell = {
                let mut loaded = lock(&self.loaded);
                loaded.retain(|_, cell| {
                    cell.get().is_none_or(|lists| {
                        lists.as_ref().is_ok_and(|lists| lists.strong_count() > 0)
                    })
                });
                Arc::clone(loaded.entry(digest.to_owned()).or_default())
            };
            let mut compiled = None;
            let weak = cell
                .get_or_init(|| async {
                    let lists = Arc::new(load().await?);
                    let weak = Arc::downgrade(&lists);
                    compiled = Some(lists);
                    Ok(weak)
                })
                .await
                .as_ref()
                .map_err(Clone::clone)?;
            // A version another load compiled whose Runs all ended since,
            // and which the engine no longer keeps, is loaded again.
            if let Some(lists) = compiled.or_else(|| weak.upgrade()) {
                self.keep(digest, &lists);
                return Ok(lists);
            }
        }
    }

    /// Keeps `lists`, the version of `digest`, as the one used last, and
    /// lets go of the versions past [`KEPT_VERSIONS`], outside the lock.
    fn keep(&self, digest: &str, lists: &Arc<FilterLists>) {
        let gone = {
            let mut kept = lock(&self.kept);
            if kept.front().is_some_and(|(newest, _)| newest == digest) {
                return;
            }
            kept.retain(|(kept_digest, _)| kept_digest != digest);
            kept.push_front((digest.to_owned(), Arc::clone(lists)));
            let past = KEPT_VERSIONS.min(kept.len());
            kept.split_off(past)
        };
        drop(gone);
    }

    /// Loads the version of `digest` from its texts in the cache, which
    /// `artifact` holds when its Run's start or resume found them, compiled
    /// here.
    async fn load(
        &self,
        digest: &str,
        artifact: Option<Arc<HeldArtifact>>,
        run: &ListsRun,
        owner: &TaskStarter,
    ) -> Result<FilterLists, Unobtained> {
        let found = match (artifact, self.home.get()) {
            (Some(artifact), _) => Some(artifact.files()),
            (None, Some(home)) => {
                let verify = run
                    .identity
                    .settings()
                    .map_or(VerifyMode::Changed, |settings| {
                        VerifyMode::of(
                            settings
                                .resolved()
                                .get(&goodfetch_protocol::browser_cache::VERIFY),
                        )
                    });
                Kept::in_home(home, owner.child(), verify)
                    .cached(digest, now_of(run.identity.clock()))
                    .await
                    .map(|(_, held)| held.files())
            }
            (None, None) => None,
        };
        let files = found.ok_or(Unobtained::NotLoaded("it is gone".to_owned()))?;
        owner
            .blocking(move || -> std::io::Result<FilterLists> {
                let manifest = manifest_of(&std::fs::read(files.join(MANIFEST_FILE))?)
                    .map_err(|failure| std::io::Error::other(failure.to_string()))?;
                let lists = manifest.lists;
                let read = |file: &str| std::fs::read_to_string(files.join(file));
                let (ads, trackers, annoyances, unbreak) = (
                    read(&lists.ads)?,
                    read(&lists.trackers)?,
                    read(&lists.annoyances)?,
                    read(&lists.unbreak)?,
                );
                Ok(FilterLists::compile(&ListTexts {
                    ads: &ads,
                    trackers: &trackers,
                    annoyances: &annoyances,
                    unbreak: &unbreak,
                }))
            })
            .await
            .map_err(|error| Unobtained::NotLoaded(error.to_string()))
    }
}

/// `run` holds to the version of `digest` in `holding`, whose files
/// `artifact` holds in the Browser cache, until it ends; the Runs that
/// ended let theirs go.
fn held_by(
    holding: &mut BTreeMap<RunId, Held>,
    run: &RunIdentity,
    digest: &str,
    artifact: Option<HeldArtifact>,
    extra: Option<extra::FetchedExtra>,
) {
    holding.retain(|_, held| !held.live.is_cancelled());
    holding.insert(
        run.id().clone(),
        Held {
            live: run.owner().child_token(),
            digest: digest.to_owned(),
            artifact: artifact.map(Arc::new),
            extra,
            last_refresh_check: None,
        },
    );
}

/// Warns in `run`'s report, once, that its Clean-up rules are not the
/// version asked for, for `fallback`.
async fn warn_of(run: &ListsRun, fallback: &Fallback) {
    let warning = RunWarning {
        code: CLEAN_UP_RULES_FALLBACK.to_owned(),
        message: format!(
            "The Run's Clean-up rules are not the version asked for: {}.",
            fallback.message
        ),
        sessions: Vec::new(),
        folder: None,
        path: None,
        details: None,
    };
    if let Err(error) = run.warnings.warn_once(warning).await {
        tracing::warn!(%error, "the warning of the Run's Clean-up rules was not kept");
    }
}

/// How many of the embedded Filter lists load at once, each on a blocking
/// task of its own (#2688).
const LISTS_AT_ONCE: usize = 3;

/// The embedded Filter lists, loaded side by side through `owner`'s
/// blocking tasks, [`LISTS_AT_ONCE`] at a time, then put together: the
/// lists' load, most of a Run's start-up, takes about the largest list's
/// time instead of all three's.
async fn embedded(owner: &TaskStarter) -> Result<FilterLists, LoadError> {
    let loaded: Vec<Result<EmbeddedList, LoadError>> =
        futures_util::stream::iter([List::Ads, List::Trackers, List::Annoyances])
            .map(|list| owner.blocking(move || EmbeddedList::load(list)))
            .buffer_unordered(LISTS_AT_ONCE)
            .collect()
            .await;
    let loaded = loaded.into_iter().collect::<Result<Vec<_>, _>>()?;
    owner
        .blocking(move || FilterLists::of_embedded(loaded))
        .await
}

/// The version of `digest`, held unless it is the embedded part: the
/// embedded part, one the cache holds, or one fetched from the daily
/// channel where it is configured or `explicit`, named by
/// `clean_up.version`.
async fn obtain(
    digest: &str,
    asked: &Asked,
    explicit: bool,
    sources: &Sources,
    now: jiff::Timestamp,
) -> Result<(Version, Option<HeldArtifact>), Unobtained> {
    if digest == EMBEDDED_DIGEST {
        return Ok((Version::embedded(), None));
    }
    if digest.parse::<Digest>().is_err() {
        return Err(Unobtained::NotADigest);
    }
    if let Some((version, held)) = sources.cached(digest, now).await {
        return Ok((version, Some(held)));
    }
    if explicit || asked.update == Update::Daily {
        let (version, held) = daily::by_digest(sources, digest, now).await?;
        return Ok((version, Some(held)));
    }
    Err(Unobtained::NotHere)
}

/// The version of `digest` this machine holds, held unless it is the
/// embedded part: the embedded part or one the cache keeps.
async fn known(
    digest: &str,
    context: &RulesContext<'_>,
    now: jiff::Timestamp,
) -> Option<(Version, Option<HeldArtifact>)> {
    if digest == EMBEDDED_DIGEST {
        return Some((Version::embedded(), None));
    }
    let verify = context.settings.map_or(VerifyMode::Changed, |settings| {
        VerifyMode::of(
            settings
                .resolved()
                .get(&goodfetch_protocol::browser_cache::VERIFY),
        )
    });
    Kept::in_home(context.home, context.owner.child(), verify)
        .cached(digest, now)
        .await
        .map(|(version, held)| (version, Some(held)))
}

/// Backfills `clean_up_digest` and `clean_up_published_at` via a deferred write
/// when a start fell back to a different digest or when resuming a run file
/// that lacks `clean_up_published_at`. Normal starts already committed both
/// columns atomically in `RunRow::insert` (ADR 0140).
async fn backfill_version_if_needed(
    run: &ListsRun,
    recorded: &str,
    version: &Version,
    resumed: bool,
) {
    let needs_write = version.digest != recorded
        || (resumed
            && matches!(
                run.state.read(run_row::clean_up_rules_report).await,
                Ok(None)
            ));
    if !needs_write {
        return;
    }
    let version_digest = version.digest.clone();
    let published_at = version.manifest.published_at;
    if let Err(error) = run
        .state
        .write_deferred(move |connection| {
            run_row::set_clean_up_version(connection, &version_digest, published_at)
        })
        .await
    {
        tracing::warn!(%error, "the Run's Clean-up rules version date was not recorded");
    }
}

/// The Clean-up rules digest `run`'s state records; none, and the failure
/// logged, when its state does not read.
async fn recorded_digest(run: &ListsRun) -> Option<String> {
    match run.state.read(run_row::clean_up_digest).await {
        Ok(digest) => digest,
        Err(error) => {
            tracing::warn!(%error, "the Run's state did not read its Clean-up rules' digest: none is recorded for it");
            None
        }
    }
}

impl CleanUpVersions for Versions {
    fn choose<'a>(&'a self, context: RulesContext<'a>) -> Answering<'a, Result<Chosen, CallError>> {
        Box::pin(self.choose_version(context))
    }

    fn held<'a>(
        &'a self,
        run: &'a RunParts,
        holding: Holding,
        context: RulesContext<'a>,
    ) -> Answering<'a, ()> {
        let run = ListsRun::of(run);
        Box::pin(async move { self.record(&run, holding, context).await })
    }

    fn refresh<'a>(
        &'a self,
        run: &'a RunParts,
        context: RulesContext<'a>,
    ) -> Answering<'a, Option<Switched>> {
        let run = ListsRun::of(run);
        Box::pin(async move { self.refresh_run(&run, context).await })
    }
}

#[cfg(test)]
mod tests;
