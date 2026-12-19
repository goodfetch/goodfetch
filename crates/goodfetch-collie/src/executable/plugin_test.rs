//! `plugin test` (ADRs 0033, 0043, 0057, 0087 and 0094; issue 212): runs a
//! Plugin kind's embedded conformance suite against a process Plugin from the
//! Product's installed executable and prints the `conformance` result document.
//!
//! Each executable embeds only the zstd-compressed suites of the contracts its
//! Product carries (Collie's executable refuses Foxhound-only kinds such as
//! `sink` and `fetch_backend` with `not_in_product` and exit code `10`).
//! The Proving ground binary and seed come from the Browser cache
//! (`GOODFETCH_BROWSERS_PATH` else Goodfetch home): used without downloading
//! when prepared or installed by `browser install proving-ground`, downloaded
//! and digest-verified on first use when online, and refused with
//! `artifact_unavailable_offline` (not retryable) under `egress.offline`.
//! When the target is an installed Plugin from the Plugin store, its latest
//! suite result (with each declared capability's `proved`, `unproved` or
//! `failed` outcome) is recorded beside the bundle so `plugin list` shows it.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_conformance::{
    PluginSuite, PluginSuiteError, PluginTarget, ProvingGround, run_plugin_suite,
};
use goodfetch_engine::browser_cache::{BrowserCache, CacheError, HeldArtifact, VerifyMode};
use goodfetch_engine::pinned_download::Fetching;
use goodfetch_engine::plugin_store::{PluginStore, StoreError};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::{BlockingPolicy, BlockingThreads, TaskOwner};
use goodfetch_engine::{Dependencies, Identity, Requested};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::cli::{CommandError, CommandFailed};
use goodfetch_protocol::connection::NOT_IN_PRODUCT;
use goodfetch_protocol::entries::error_code;
use goodfetch_protocol::formats::{Compatibility, Rule};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, ProtocolFailure};
use goodfetch_protocol::plugin::index::ConformanceResult;
use goodfetch_protocol::plugin::{
    FILE_NAME, MANIFEST_VERSION, PLUGIN_PROTOCOL_UNSUPPORTED, PluginKindName, PluginManifest,
};
use goodfetch_protocol::result_document::{ConformanceDocument, Outcome, ResultDocument};
use serde::Deserialize;
use serde_json::Value;

use super::daemon::Machine;
use super::exit_codes;
use super::output::{self, Human};
use crate::pins::{ProvingGroundPins, proving_ground_pins};
use crate::plugin_suites::PluginSuites;

/// Arguments parsed for `plugin test`.
pub(super) struct Options {
    /// Installed Plugin name in the Plugin store, or path to a local Plugin
    /// bundle directory or `goodfetch-plugin.json` manifest file.
    pub(super) target: String,
    /// Plugin kind whose suite to run; inferred when the manifest declares one.
    pub(super) kind: Option<String>,
    /// Optional path where the `conformance` result document JSON is written.
    pub(super) out: Option<PathBuf>,
    /// Whether to print the `conformance` result document JSON on stdout.
    pub(super) json: bool,
    /// Optional extra arguments passed to the Plugin executable.
    pub(super) arguments: Vec<String>,
}

/// The Proving ground binary and seed ready to run locally, holding shared
/// Browser cache locks until dropped so clean-up cannot remove them mid-run.
struct PreparedProvingGround {
    /// Path to the verified `goodfetch-proving-ground[.exe]` executable.
    executable: PathBuf,
    /// The pinned decimal seed read from the verified seed artifact.
    seed: u64,
    _held: Vec<HeldArtifact>,
}

/// Prepares the Proving ground executable and seed artifacts in `cache`
/// according to `pins` (ADRs 0025, 0033, 0043 and 0115; issue 212).
async fn prepare_proving_ground(
    cache: &BrowserCache,
    blocking: &BlockingThreads,
    pins: &ProvingGroundPins,
    pinned_by: &PinnedBy,
    fetching: &Fetching,
    now: jiff::Timestamp,
) -> Result<PreparedProvingGround, CacheError> {
    let binary_held = prepare_one(cache, &pins.binary, pinned_by, fetching, now).await?;
    let seed_held = prepare_one(cache, &pins.seed, pinned_by, fetching, now).await?;

    let binary_name = url_file_name(&pins.binary.url, default_binary_name());
    let executable = binary_held.files().join(&binary_name);
    let seed_name = url_file_name(&pins.seed.url, "seed.txt");
    let seed_path = seed_held.files().join(&seed_name);
    let seed = blocking.run(move || read_seed_file(&seed_path)).await?;

    Ok(PreparedProvingGround {
        executable,
        seed,
        _held: vec![binary_held, seed_held],
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on BlockingThreads, off any async worker"
)]
fn read_seed_file(seed_path: &Path) -> Result<u64, CacheError> {
    let seed_text = std::fs::read_to_string(seed_path).map_err(|source| CacheError::Cache {
        path: seed_path.to_path_buf(),
        source,
    })?;
    seed_text.trim().parse().map_err(|error| CacheError::Cache {
        path: seed_path.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the Proving ground seed file is not an unsigned integer: {error}"),
        ),
    })
}

async fn prepare_one(
    cache: &BrowserCache,
    pin: &goodfetch_engine::browser_cache::PinnedArtifact,
    pinned_by: &PinnedBy,
    fetching: &Fetching,
    now: jiff::Timestamp,
) -> Result<HeldArtifact, CacheError> {
    if pin.archive_digest.is_none()
        && let Some(held) = cache.find_prepared(&pin.id, now).await?
    {
        return Ok(held);
    }
    let prepared = cache
        .prepare(pin, pinned_by, fetching, now, &mut |progress| {
            tracing::debug!(
                artifact = %progress.artifact.name,
                received = progress.received_bytes,
                total = ?progress.total_bytes,
                "downloading Proving ground artifact",
            );
        })
        .await?;
    Ok(prepared.artifact)
}

fn default_binary_name() -> &'static str {
    if cfg!(windows) {
        "goodfetch-proving-ground.exe"
    } else {
        "goodfetch-proving-ground"
    }
}

fn url_file_name(url: &str, fallback: &str) -> String {
    url.rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

/// Runs `plugin test` from the CLI.
pub(super) fn run(
    options: Options,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    suites: PluginSuites,
    human: &Human,
) -> ExitCode {
    let identity = machine.identity;
    let settings = match machine.settings() {
        Ok(settings) => settings,
        Err(failure) => return failure.print(options.json, human),
    };
    let resolved = match resolve_target(&options.target, options.arguments, machine.home.plugins())
    {
        Ok(resolved) => resolved,
        Err(exit) => return fail_protocol(exit.0, exit.1, options.json, human),
    };
    let kind = match select_kind(&resolved.target.manifest, options.kind.as_deref(), identity) {
        Ok(kind) => kind,
        Err(KindSelectionError::NotInProduct(requested)) => {
            return refuse_not_in_product(identity, &requested, options.json, human);
        }
        Err(KindSelectionError::Invalid(message)) => {
            return fail_protocol(ProtocolFailure::InvalidParams, message, options.json, human);
        }
    };
    let suite = match load_embedded_suite(suites, &kind, identity) {
        Ok(suite) => suite,
        Err((failure, message)) => return fail_protocol(failure, message, options.json, human),
    };
    let prepared = match prepare_for_cli(settings, machine, dependencies, options.json, human) {
        Ok(prepared) => prepared,
        Err(code) => return code,
    };
    let running = match RunningProvingGround::start(&prepared.executable, prepared.seed) {
        Ok(running) => running,
        Err(message) => {
            return fail_protocol(ProtocolFailure::InternalError, message, options.json, human);
        }
    };
    let endpoint = ProvingGround::local(&running.address);
    let document = match run_plugin_suite(&suite, &resolved.target, &endpoint) {
        Ok(document) => document,
        Err(error) => {
            drop(running);
            return fail_suite_error(&error, options.json, human);
        }
    };
    drop(running);

    if let Some(bundle) = &resolved.installed_bundle {
        let recorded = conformance_result_of(&document, &identity.product_version.to_string());
        if let Err(error) =
            PluginStore::new(machine.home.plugins()).record_conformance(bundle, recorded)
        {
            return fail_protocol(
                ProtocolFailure::InternalError,
                format!("the Plugin conformance result could not be recorded: {error}"),
                options.json,
                human,
            );
        }
    }

    let written = ResultDocument::Conformance(document.clone());
    if let Some(path) = &options.out
        && let Err(message) = write_result_file(path, &written)
    {
        return fail_protocol(ProtocolFailure::InternalError, message, options.json, human);
    }

    if options.json {
        output::json(&written);
    } else {
        print_human(&document);
    }
    ExitCode::SUCCESS
}

fn load_embedded_suite(
    suites: PluginSuites,
    kind: &PluginKindName,
    identity: &Identity,
) -> Result<PluginSuite, (ProtocolFailure, String)> {
    match suites.load(kind.as_str()) {
        Ok(Some(suite)) => Ok(suite),
        Ok(None) => Err((
            ProtocolFailure::InvalidParams,
            format!(
                "no conformance suite is embedded in {} for Plugin kind `{kind}`",
                identity.product.name()
            ),
        )),
        Err(error) => Err((ProtocolFailure::InternalError, error.to_string())),
    }
}

fn prepare_for_cli(
    settings: &Resolved,
    machine: &Machine<'_>,
    dependencies: Dependencies,
    json: bool,
    human: &Human,
) -> Result<PreparedProvingGround, ExitCode> {
    let identity = machine.identity;
    let pinned_by = PinnedBy {
        product: identity.product,
        product_version: identity.product_version.clone(),
    };
    let pins = proving_ground_pins(&identity.product_version);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let keys = super::carried_driver_slot(dependencies, Arc::clone(&owner));
    let blocking = owner.blocking_threads();
    let cache = BrowserCache::new(&machine.cache_location(), blocking.clone()).with_verify(
        VerifyMode::of(settings.get(&goodfetch_protocol::browser_cache::VERIFY)),
    );
    let now = machine.clock.timestamp();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            fail_protocol(
                ProtocolFailure::InternalError,
                format!("the Tokio runtime could not start: {error}"),
                json,
                human,
            )
        })?;
    runtime
        .block_on(async {
            let fetching = Fetching::of(settings, machine.clock, &owner, Some(&keys)).await;
            prepare_proving_ground(&cache, &blocking, &pins, &pinned_by, &fetching, now).await
        })
        .map_err(|error| output::fail(error.to_call_error().to_error_object(), None, json, human))
}

fn write_result_file(path: &Path, written: &ResultDocument) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(written)
        .map_err(|error| format!("could not serialize conformance document: {error}"))?;
    bytes.push(b'\n');
    goodfetch_engine::durable::replace(path, &bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Derives a summary outcome across all declared capabilities of `document`.
fn summary_outcome(document: &ConformanceDocument) -> Outcome {
    if document
        .capabilities()
        .iter()
        .any(|cap| cap.outcome() == Outcome::Failed)
    {
        Outcome::Failed
    } else if !document.capabilities().is_empty()
        && document
            .capabilities()
            .iter()
            .all(|cap| cap.outcome() == Outcome::Proved)
    {
        Outcome::Proved
    } else {
        Outcome::Unproved
    }
}

/// Converts a [`ConformanceDocument`] into the [`ConformanceResult`] persisted
/// in the Plugin store and reported by `plugin list` (ADR 0033, issue 212).
#[must_use]
fn conformance_result_of(
    document: &ConformanceDocument,
    engine_version: &str,
) -> ConformanceResult {
    let capabilities = document
        .capabilities()
        .iter()
        .map(|cap| (cap.name().to_owned(), cap.outcome()))
        .collect();
    ConformanceResult {
        suite: document.header().suite.name.clone(),
        passed: !document.blocks(),
        engine_version: engine_version.to_owned(),
        capabilities,
    }
}

struct ResolvedTarget {
    target: PluginTarget,
    installed_bundle: Option<PathBuf>,
}

fn resolve_target(
    target: &str,
    arguments: Vec<String>,
    plugins_folder: PathBuf,
) -> Result<ResolvedTarget, (ProtocolFailure, String)> {
    let path = Path::new(target);
    if path.exists() {
        let (folder, manifest_path) = if path.is_dir() {
            let folder = std::fs::canonicalize(path).map_err(|error| {
                (
                    ProtocolFailure::InvalidParams,
                    format!("cannot read Plugin folder `{target}`: {error}"),
                )
            })?;
            let manifest_path = folder.join(FILE_NAME);
            (folder, manifest_path)
        } else {
            let manifest_path = std::fs::canonicalize(path).map_err(|error| {
                (
                    ProtocolFailure::InvalidParams,
                    format!("cannot read Plugin manifest `{target}`: {error}"),
                )
            })?;
            let folder = manifest_path
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    (
                        ProtocolFailure::InvalidParams,
                        format!("manifest `{target}` has no parent folder"),
                    )
                })?;
            (folder, manifest_path)
        };
        let manifest = read_local_manifest(&manifest_path)?;
        let executable = folder.join(&manifest.entrypoint);
        return Ok(ResolvedTarget {
            target: PluginTarget {
                manifest,
                executable,
                arguments,
                environment: BTreeMap::new(),
                folder,
            },
            installed_bundle: None,
        });
    }

    let installed =
        PluginStore::new(plugins_folder)
            .installed(target)
            .map_err(|error| match error {
                StoreError::Name(_)
                | StoreError::NotInstalled(_)
                | StoreError::Versions { .. }
                | StoreError::Manifest { .. }
                | StoreError::ManifestVersion { .. }
                | StoreError::Misnamed { .. } => {
                    (ProtocolFailure::InvalidParams, error.to_string())
                }
                other => (ProtocolFailure::InternalError, other.to_string()),
            })?;
    let executable = installed.bundle.join(&installed.manifest.entrypoint);
    let folder = installed.bundle.clone();
    Ok(ResolvedTarget {
        target: PluginTarget {
            manifest: installed.manifest,
            executable,
            arguments,
            environment: BTreeMap::new(),
            folder,
        },
        installed_bundle: Some(installed.bundle),
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI manifest reading runs synchronously on the command thread, outside any async worker"
)]
fn read_local_manifest(path: &Path) -> Result<PluginManifest, (ProtocolFailure, String)> {
    let json = std::fs::read(path).map_err(|error| {
        (
            ProtocolFailure::InvalidParams,
            format!("cannot read Plugin manifest {}: {error}", path.display()),
        )
    })?;
    let found = PluginManifest::version_of(&json)
        .map_err(|error| (ProtocolFailure::InvalidParams, error.to_string()))?;
    match Rule::Default.compatibility(MANIFEST_VERSION, found) {
        Compatibility::Compatible => PluginManifest::read(&json)
            .map_err(|error| (ProtocolFailure::InvalidParams, error.to_string())),
        compatibility => Err((
            ProtocolFailure::InvalidParams,
            format!(
                "manifest {} is version {found}, incompatible with {MANIFEST_VERSION} ({compatibility:?})",
                path.display()
            ),
        )),
    }
}

enum KindSelectionError {
    NotInProduct(String),
    Invalid(String),
}

fn select_kind(
    manifest: &PluginManifest,
    requested: Option<&str>,
    identity: &Identity,
) -> Result<PluginKindName, KindSelectionError> {
    if let Some(raw) = requested {
        let kind = PluginKindName::new(raw).ok_or_else(|| {
            KindSelectionError::Invalid(format!("`{raw}` is not a valid Plugin kind name"))
        })?;
        if !kind.in_product(identity.product) {
            return Err(KindSelectionError::NotInProduct(kind.as_str().to_owned()));
        }
        if !manifest.kinds.contains(&kind) {
            return Err(KindSelectionError::Invalid(format!(
                "Plugin `{}` does not declare kind `{kind}`",
                manifest.name
            )));
        }
        return Ok(kind);
    }

    if manifest.kinds.is_empty() {
        return Err(KindSelectionError::Invalid(format!(
            "Plugin `{}` declares no Plugin kind",
            manifest.name
        )));
    }
    if manifest.kinds.len() == 1 {
        let kind = *manifest
            .kinds
            .iter()
            .next()
            .expect("invariant: checked len == 1");
        if !kind.in_product(identity.product) {
            return Err(KindSelectionError::NotInProduct(kind.as_str().to_owned()));
        }
        return Ok(kind);
    }

    if let Some(unsupported) = manifest
        .kinds
        .iter()
        .find(|kind| !kind.in_product(identity.product))
        && manifest
            .kinds
            .iter()
            .all(|kind| !kind.in_product(identity.product))
    {
        return Err(KindSelectionError::NotInProduct(
            unsupported.as_str().to_owned(),
        ));
    }
    let names: Vec<&str> = manifest.kinds.iter().map(PluginKindName::as_str).collect();
    Err(KindSelectionError::Invalid(format!(
        "Plugin `{}` declares multiple kinds ({}); pass `--kind <kind>` to choose one",
        manifest.name,
        names.join(", ")
    )))
}

fn refuse_not_in_product(
    identity: &Identity,
    requested: &str,
    json: bool,
    human: &Human,
) -> ExitCode {
    let (message, details) =
        identity.not_in_product(Requested::Name(requested), Product::Foxhound, false);
    let details = match serde_json::to_value(details) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let failed = CommandFailed {
        error: CommandError {
            code: NOT_IN_PRODUCT.name.to_owned(),
            group: NOT_IN_PRODUCT.group,
            retryable: NOT_IN_PRODUCT.retryable,
            message,
            operation: None,
            details,
        },
    };
    output::failed(&failed, json, human);
    ExitCode::from(exit_codes::of_error(
        NOT_IN_PRODUCT.name,
        NOT_IN_PRODUCT.group,
    ))
}

fn fail_protocol(failure: ProtocolFailure, message: String, json: bool, human: &Human) -> ExitCode {
    let failed = CommandFailed {
        error: CommandError {
            code: failure.name().to_owned(),
            group: failure.group(),
            retryable: false,
            message,
            operation: None,
            details: serde_json::Map::new(),
        },
    };
    output::failed(&failed, json, human);
    ExitCode::from(exit_codes::of_error(failure.name(), failure.group()))
}

fn fail_suite_error(error: &PluginSuiteError, json: bool, human: &Human) -> ExitCode {
    let (name, response) = match error {
        PluginSuiteError::HelloNotAccepted(refusal) => {
            (Some(refusal.code().as_str().to_owned()), None)
        }
        PluginSuiteError::HelloRefused { error: obj } => (
            obj.pointer("/data/code")
                .and_then(Value::as_str)
                .map(str::to_owned),
            Some(obj),
        ),
        other => {
            return fail_protocol(
                ProtocolFailure::InternalError,
                other.to_string(),
                json,
                human,
            );
        }
    };
    // A Plugin may name a newer code. Only a local refusal or an answer
    // without a wire class needs the catalog to supply its group.
    let wire = response
        .and_then(|obj| obj.get("code"))
        .and_then(Value::as_i64)
        .and_then(|raw| i32::try_from(raw).ok());
    let code = name.unwrap_or_else(|| {
        match wire {
            Some(class) => {
                ProtocolFailure::from_code(class).map_or("internal", ProtocolFailure::name)
            }
            None => PLUGIN_PROTOCOL_UNSUPPORTED.name,
        }
        .to_owned()
    });
    let class = wire
        .or_else(|| error_code(&code).map(|definition| definition.group.json_rpc_class()))
        .unwrap_or_else(|| ProtocolFailure::InternalError.code());
    let retryable = response
        .and_then(|obj| obj.pointer("/data/retryable"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = response
        .and_then(|obj| obj.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| error.to_string(), str::to_owned);
    let failure = ErrorObject {
        code: class,
        message,
        data: ErrorData {
            code,
            retryable,
            details: response
                .and_then(|obj| obj.get("data"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        },
    };
    output::fail(failure, None, json, human)
}

fn print_human(document: &ConformanceDocument) {
    let header = document.header();
    output::line(&format!(
        "suite {} v{} against {}: {}",
        header.suite.name,
        header.suite.version,
        header.target.name,
        summary_outcome(document).as_str(),
    ));
    for capability in document.capabilities() {
        output::line(&format!(
            "  {}: {}",
            capability.name(),
            capability.outcome().as_str()
        ));
    }
}

#[derive(Deserialize)]
struct ServeLine {
    address: String,
}

/// Maximum wait for `goodfetch-proving-ground serve` to print its listening
/// address JSON line on stdout.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum stderr bytes captured into startup diagnostics.
const MAX_STDERR_BYTES: u64 = 4096;

/// A local `goodfetch-proving-ground serve` child process, always terminated
/// and reaped on drop so no orphaned Proving ground survives `plugin test`.
struct RunningProvingGround {
    address: String,
    child: Child,
}

impl RunningProvingGround {
    fn start(executable: &Path, seed: u64) -> Result<Self, String> {
        Self::start_with_timeout(executable, seed, STARTUP_TIMEOUT)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "spawns the local Proving ground child process synchronously on the CLI command thread, outside any async worker"
    )]
    fn start_with_timeout(executable: &Path, seed: u64, timeout: Duration) -> Result<Self, String> {
        let mut stderr_file = tempfile::tempfile()
            .map_err(|error| format!("cannot allocate stderr capture file: {error}"))?;
        let stderr_stdio = stderr_file
            .try_clone()
            .map_err(|error| format!("cannot clone stderr capture file: {error}"))?;

        let mut child = Command::new(executable)
            .args([
                "serve",
                "--seed",
                &seed.to_string(),
                "--copy",
                "local",
                "--address",
                "127.0.0.1:0",
                "--network-profile",
                "none",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_stdio))
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", executable.display()))?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the Proving ground had no stdout".to_owned());
        };
        let runtime = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                let _ = child.kill();
                let _ = child.wait();
                format!("the Tokio runtime could not start: {error}")
            })?;
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let blocking = owner.blocking_threads();
        let line_result = runtime.block_on(async {
            let read_future = blocking.run(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                reader.read_line(&mut line).map(|_| line)
            });
            let result = tokio::time::timeout(timeout, read_future).await;
            if result.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            owner.stop().await;
            result
        });

        let line = match line_result {
            Ok(Ok(line)) => line,
            Ok(Err(error)) => {
                let _ = child.kill();
                let _ = child.wait();
                let stderr = read_captured_stderr(&mut stderr_file);
                return Err(format_startup_error(
                    &format!("could not read the Proving ground startup line: {error}"),
                    &stderr,
                ));
            }
            Err(_) => {
                let stderr = read_captured_stderr(&mut stderr_file);
                return Err(format_startup_error(
                    &format!(
                        "the Proving ground did not report its address within {}s",
                        timeout.as_secs_f64()
                    ),
                    &stderr,
                ));
            }
        };
        let parsed: ServeLine = serde_json::from_str(line.trim()).map_err(|error| {
            let _ = child.kill();
            let _ = child.wait();
            let stderr = read_captured_stderr(&mut stderr_file);
            format_startup_error(
                &format!("the Proving ground printed an invalid startup line ({error}): {line:?}"),
                &stderr,
            )
        })?;
        Ok(Self {
            address: parsed.address,
            child,
        })
    }
}

fn read_captured_stderr(file: &mut std::fs::File) -> String {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    let _ = file.take(MAX_STDERR_BYTES).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn format_startup_error(message: &str, stderr: &str) -> String {
    if stderr.is_empty() {
        message.to_owned()
    } else {
        format!("{message}; stderr: {stderr}")
    }
}

impl Drop for RunningProvingGround {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test writes temporary shell fixtures synchronously outside any async worker"
    )]
    fn running_proving_ground_captures_stderr_and_enforces_startup_timeout() {
        use std::os::unix::fs::PermissionsExt as _;

        let write_exec = |path: &Path, script: &str| {
            std::fs::write(path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Early exit with stderr diagnostic is surfaced in the error message.
        let failing = dir.path().join("fail-pg");
        write_exec(&failing, "#!/bin/sh\necho 'boom on stderr' >&2\nexit 1\n");
        let err = RunningProvingGround::start_with_timeout(&failing, 1, Duration::from_secs(2))
            .err()
            .expect("failing child must error");
        assert!(
            err.contains("boom on stderr"),
            "expected stderr diagnostic in error, got: {err}"
        );

        // 2. Stalled child that never prints a startup line times out and is killed.
        let stalled = dir.path().join("stall-pg");
        write_exec(
            &stalled,
            "#!/bin/sh\necho 'still booting' >&2\nexec sleep 30\n",
        );
        let err = RunningProvingGround::start_with_timeout(&stalled, 1, Duration::from_millis(150))
            .err()
            .expect("stalled child must time out");
        assert!(
            err.contains("did not report its address"),
            "expected timeout message, got: {err}"
        );
        assert!(
            err.contains("still booting"),
            "expected captured stderr on timeout, got: {err}"
        );
    }
}
