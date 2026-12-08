//! First-party Sink processes (ADRs 0026, 0033, 0067 and 0127; issue 1176):
//! destinations the main Goodfetch binary does not carry are served by one
//! first-party executable crate under `crates/foxhound/sinks/` per destination,
//! speaking ADR 0033's `sink.*` JSON-RPC protocol over stdio, released at the
//! engine's version, and cached and verified by SHA-256 digest before launch.
//!
//! This module provides the reusable resolution, digest cache, process
//! lifecycle, and ADR 0127 failure-mapping layer shared by MongoDB (`#1176`)
//! and every first-party Sink process that follows (`#1179+`).

use std::fmt::{self, Write as _};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::mask::{Masks, Scope as MaskScope};
use goodfetch_engine::plugin_gate::PluginFetch;
use goodfetch_engine::plugin_host::instance::{InMemoryPlugin, PluginInstance, Scope};
use goodfetch_engine::plugin_host::process::PluginProcess;
use goodfetch_engine::plugin_kinds::run_plugins::RunKindPlugin;
use goodfetch_engine::settings::{Layers, Resolved, resolve};
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::sink::{SinkType, WriteMode};
use goodfetch_protocol::plugin::{COOKIE, COOKIE_VARIABLE, PluginManifest};
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_protocol::settings::SettingsLayer;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;

use crate::contract::{Batch, Failure, Primitives, Probe, RunCopy, Written};
use crate::plugin_sink::{PluginSink, PluginSinkError, SinkAccounts, map_plugin_failure};
use crate::throughput::DEFAULT_WRITE_TIMEOUT;

/// Engine release version matched by every first-party Sink process (ADR 0026).
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Environment variable supplying the destination connection string / URI.
pub const ENV_DESTINATION: &str = "GOODFETCH_SINK_DESTINATION";
/// Environment variable supplying the target collection / table / index name.
pub const ENV_TARGET: &str = "GOODFETCH_SINK_TARGET";
/// Environment variable supplying an optional explicit database / namespace name.
pub const ENV_DATABASE: &str = "GOODFETCH_SINK_DATABASE";
/// Optional environment variable pointing to a directory containing built
/// first-party Sink process binaries (used in development and tests).
pub const ENV_PROCESS_DIR: &str = "GOODFETCH_SINK_PROCESS_DIR";

/// Static descriptor for one first-party Sink process executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkProcessSpec {
    /// The catalog [`SinkType`] served by this executable.
    pub sink_type: SinkType,
    /// Binary / crate name (e.g. `"goodfetch-plugin-sink-mongodb"`).
    pub binary_name: &'static str,
    /// Default target collection / table name when `sinks.<name>.target` is unset.
    pub default_target: &'static str,
}

impl SinkProcessSpec {
    /// Platform executable filename (appends `.exe` on Windows).
    #[must_use]
    pub fn executable_filename(self) -> String {
        if cfg!(windows) {
            format!("{}.exe", self.binary_name)
        } else {
            self.binary_name.to_owned()
        }
    }
}

/// Returns the first-party Sink process descriptor for `sink_type`, or `None`
/// when `sink_type` is in-binary, a Bridge Sink, or not yet implemented.
#[must_use]
pub const fn first_party_sink_process(sink_type: SinkType) -> Option<SinkProcessSpec> {
    match sink_type {
        SinkType::Mongodb => Some(SinkProcessSpec {
            sink_type: SinkType::Mongodb,
            binary_name: "goodfetch-plugin-sink-mongodb",
            default_target: "records",
        }),
        _ => None,
    }
}

/// Branded lowercase SHA-256 digest (`sha256:<64 lowercase hex>`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest(String);

impl Sha256Digest {
    /// Parses and validates a `sha256:<64 lowercase hex>` digest string.
    ///
    /// # Errors
    ///
    /// Returns [`SinkProcessError::InvalidDigest`] when `raw` does not match
    /// `sha256:<64 lowercase hex>`.
    pub fn parse(raw: &str) -> Result<Self, SinkProcessError> {
        let trimmed = raw.trim();
        let Some(hex) = trimmed.strip_prefix("sha256:") else {
            return Err(SinkProcessError::InvalidDigest(format!(
                "digest `{trimmed}` must start with `sha256:`"
            )));
        };
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(SinkProcessError::InvalidDigest(format!(
                "digest `{trimmed}` must have 64 lowercase hexadecimal digits"
            )));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Computes the SHA-256 digest of `bytes`.
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut out = String::with_capacity("sha256:".len() + 64);
        out.push_str("sha256:");
        for byte in digest {
            let _ = write!(out, "{byte:02x}");
        }
        Self(out)
    }

    /// Computes the SHA-256 digest of the file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`SinkProcessError::Io`] when `path` cannot be read.
    #[expect(
        clippy::disallowed_methods,
        reason = "digest calculation runs on blocking threads before spawning a sink process"
    )]
    pub fn of_file(path: &Path) -> Result<Self, SinkProcessError> {
        let bytes = std::fs::read(path).map_err(|source| SinkProcessError::Io {
            context: format!("reading sink process binary `{}`", path.display()),
            source,
        })?;
        Ok(Self::of_bytes(&bytes))
    }

    /// Full `sha256:<hex>` text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Lowercase 64-character hex portion without the `sha256:` prefix.
    #[must_use]
    pub fn hex(&self) -> &str {
        self.0
            .strip_prefix("sha256:")
            .expect("invariant: Sha256Digest always starts with sha256:")
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Errors raised while resolving, verifying, caching, or spawning a
/// first-party Sink process.
#[derive(Debug, thiserror::Error)]
pub enum SinkProcessError {
    /// A digest string was malformed.
    #[error("invalid sink process digest: {0}")]
    InvalidDigest(String),
    /// The requested sink process version does not match the engine version.
    #[error(
        "sink process `{binary}` version `{actual}` does not match engine version `{expected}`"
    )]
    VersionMismatch {
        /// Binary name.
        binary: String,
        /// Required engine version.
        expected: String,
        /// Supplied version.
        actual: String,
    },
    /// The binary's SHA-256 digest did not match the expected digest.
    #[error("sink process `{binary}` digest mismatch: expected `{expected}`, found `{actual}`")]
    DigestMismatch {
        /// Binary name.
        binary: String,
        /// Expected pinned or cached digest.
        expected: Sha256Digest,
        /// Actual computed SHA-256 digest.
        actual: Sha256Digest,
    },
    /// No verified binary was found in the cache or search directories.
    #[error("sink process `{binary}` (version `{version}`) not found: {detail}")]
    NotFound {
        /// Binary name.
        binary: String,
        /// Engine version.
        version: String,
        /// Diagnostic detail.
        detail: String,
    },
    /// File-system I/O error while reading or caching the binary.
    #[error("sink process cache I/O error ({context}): {source}")]
    Io {
        /// Operation description.
        context: String,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },
    /// OS refused to start the verified binary.
    #[error("failed to start sink process `{binary}`: {source}")]
    SpawnFailed {
        /// Binary name.
        binary: String,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },
    /// Error from the underlying `sink.*` JSON-RPC protocol.
    #[error(transparent)]
    Protocol(#[from] PluginSinkError),
}

/// A verified, digest-cached first-party Sink process binary ready to spawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedSinkProcess {
    /// Descriptor of the Sink process.
    pub spec: SinkProcessSpec,
    /// Release version verified to equal [`ENGINE_VERSION`].
    pub version: String,
    /// Verified SHA-256 digest of the executable on disk.
    pub digest: Sha256Digest,
    /// Absolute path to the cached executable.
    pub path: PathBuf,
}

impl CachedSinkProcess {
    /// Re-verifies that `self.version == ENGINE_VERSION` and that the bytes at
    /// `self.path` still match `self.digest`, refusing any tampering or
    /// corruption with [`SinkProcessError::DigestMismatch`].
    ///
    /// # Errors
    ///
    /// [`SinkProcessError::VersionMismatch`], [`SinkProcessError::DigestMismatch`],
    /// or [`SinkProcessError::Io`].
    pub fn verify(&self) -> Result<(), SinkProcessError> {
        ensure_engine_version(self.spec.binary_name, &self.version)?;
        let actual = Sha256Digest::of_file(&self.path)?;
        if actual != self.digest {
            return Err(SinkProcessError::DigestMismatch {
                binary: self.spec.binary_name.to_owned(),
                expected: self.digest.clone(),
                actual,
            });
        }
        Ok(())
    }
}

/// Content-addressed local cache of first-party Sink process executables,
/// keyed by `(binary_name, engine_version, sha256_digest)`.
///
/// Layout:
/// ```text
/// <root>/<binary_name>/<version>/<sha256-hex>/<binary_filename>
/// <root>/<binary_name>/<version>/current.digest
/// ```
#[derive(Clone, Debug)]
pub struct SinkProcessCache {
    root: PathBuf,
}

impl SinkProcessCache {
    /// Opens or creates a cache rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Root directory of this cache.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Exact path where `(spec, version, digest)` is stored.
    #[must_use]
    pub fn entry_path(
        &self,
        spec: SinkProcessSpec,
        version: &str,
        digest: &Sha256Digest,
    ) -> PathBuf {
        self.root
            .join(spec.binary_name)
            .join(version)
            .join(digest.hex())
            .join(spec.executable_filename())
    }

    fn current_digest_path(&self, spec: SinkProcessSpec, version: &str) -> PathBuf {
        self.root
            .join(spec.binary_name)
            .join(version)
            .join("current.digest")
    }

    /// Verifies `version == ENGINE_VERSION` and `Sha256Digest::of_bytes(bytes) == expected`,
    /// then atomically caches `bytes` with executable permissions.
    ///
    /// # Errors
    ///
    /// Refuses version mismatches ([`SinkProcessError::VersionMismatch`]) and
    /// digest mismatches ([`SinkProcessError::DigestMismatch`]) without writing
    /// the binary into the cache.
    #[expect(
        clippy::disallowed_methods,
        reason = "cache installation runs on blocking threads before spawning a sink process"
    )]
    pub fn install_bytes(
        &self,
        spec: SinkProcessSpec,
        version: &str,
        expected: &Sha256Digest,
        bytes: &[u8],
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        ensure_engine_version(spec.binary_name, version)?;
        let actual = Sha256Digest::of_bytes(bytes);
        if actual != *expected {
            return Err(SinkProcessError::DigestMismatch {
                binary: spec.binary_name.to_owned(),
                expected: expected.clone(),
                actual,
            });
        }
        let dest = self.entry_path(spec, version, expected);
        let parent = dest
            .parent()
            .expect("invariant: entry_path always has a parent directory");
        std::fs::create_dir_all(parent).map_err(|source| SinkProcessError::Io {
            context: format!("creating sink process cache dir `{}`", parent.display()),
            source,
        })?;
        let tmp = parent.join(format!(
            ".{}.tmp.{}",
            spec.executable_filename(),
            std::process::id()
        ));
        std::fs::write(&tmp, bytes).map_err(|source| SinkProcessError::Io {
            context: format!("writing temporary sink binary `{}`", tmp.display()),
            source,
        })?;
        set_executable(&tmp)?;
        std::fs::rename(&tmp, &dest).map_err(|source| SinkProcessError::Io {
            context: format!(
                "moving sink binary `{}` into `{}`",
                tmp.display(),
                dest.display()
            ),
            source,
        })?;
        let digest_record = self.current_digest_path(spec, version);
        std::fs::write(&digest_record, format!("{}\n", expected.as_str())).map_err(|source| {
            SinkProcessError::Io {
                context: format!("recording sink digest `{}`", digest_record.display()),
                source,
            }
        })?;
        Ok(CachedSinkProcess {
            spec,
            version: version.to_owned(),
            digest: expected.clone(),
            path: dest,
        })
    }

    /// Reads a candidate binary from `source`, verifies its version and
    /// optional `expected` digest (refusing any mismatch), and installs it
    /// into the digest cache.
    ///
    /// # Errors
    ///
    /// [`SinkProcessError::VersionMismatch`], [`SinkProcessError::DigestMismatch`],
    /// or [`SinkProcessError::Io`].
    #[expect(
        clippy::disallowed_methods,
        reason = "cache installation runs on blocking threads before spawning a sink process"
    )]
    pub fn install_from_path(
        &self,
        spec: SinkProcessSpec,
        version: &str,
        expected: Option<&Sha256Digest>,
        source: &Path,
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        ensure_engine_version(spec.binary_name, version)?;
        let bytes = std::fs::read(source).map_err(|err| SinkProcessError::Io {
            context: format!("reading candidate sink binary `{}`", source.display()),
            source: err,
        })?;
        let actual = Sha256Digest::of_bytes(&bytes);
        let digest = match expected {
            Some(pin) if *pin != actual => {
                return Err(SinkProcessError::DigestMismatch {
                    binary: spec.binary_name.to_owned(),
                    expected: pin.clone(),
                    actual,
                });
            }
            Some(pin) => pin.clone(),
            None => actual,
        };
        self.install_bytes(spec, version, &digest, &bytes)
    }

    /// Resolves `(spec, version, expected)` from the cache and re-verifies its
    /// on-disk SHA-256 digest before returning it.
    ///
    /// # Errors
    ///
    /// Returns [`SinkProcessError::NotFound`] if absent,
    /// [`SinkProcessError::VersionMismatch`] if `version != ENGINE_VERSION`, or
    /// [`SinkProcessError::DigestMismatch`] if the cached binary was modified.
    pub fn resolve_verified(
        &self,
        spec: SinkProcessSpec,
        version: &str,
        expected: &Sha256Digest,
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        ensure_engine_version(spec.binary_name, version)?;
        let path = self.entry_path(spec, version, expected);
        if !path.is_file() {
            return Err(SinkProcessError::NotFound {
                binary: spec.binary_name.to_owned(),
                version: version.to_owned(),
                detail: format!("not cached for digest `{expected}`"),
            });
        }
        let cached = CachedSinkProcess {
            spec,
            version: version.to_owned(),
            digest: expected.clone(),
            path,
        };
        cached.verify()?;
        Ok(cached)
    }

    /// Resolves a verified first-party Sink process for [`ENGINE_VERSION`]:
    /// 1. When `expected_digest` is pinned, first checks the cache (refusing
    ///    any corrupted entry immediately), then checks `search_dirs` and
    ///    caches only if the SHA-256 matches `expected_digest`.
    /// 2. When no explicit pin is supplied, checks `search_dirs` (caching by
    ///    computed SHA-256), falling back to the previously recorded
    ///    `current.digest` entry in the cache (verifying its SHA-256 on disk).
    ///
    /// # Errors
    ///
    /// [`SinkProcessError::DigestMismatch`], [`SinkProcessError::NotFound`],
    /// [`SinkProcessError::InvalidDigest`], or [`SinkProcessError::Io`].
    #[expect(
        clippy::disallowed_methods,
        reason = "binary discovery and digest verification run on blocking threads"
    )]
    pub fn resolve_from_search_paths(
        &self,
        spec: SinkProcessSpec,
        expected_digest: Option<&Sha256Digest>,
        search_dirs: &[PathBuf],
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        let filename = spec.executable_filename();
        if let Some(pin) = expected_digest {
            match self.resolve_verified(spec, ENGINE_VERSION, pin) {
                Ok(cached) => return Ok(cached),
                Err(SinkProcessError::NotFound { .. }) => {}
                Err(other) => return Err(other),
            }
            for dir in search_dirs {
                let candidate = dir.join(&filename);
                if candidate.is_file() {
                    return self.install_from_path(spec, ENGINE_VERSION, Some(pin), &candidate);
                }
            }
            return Err(SinkProcessError::NotFound {
                binary: spec.binary_name.to_owned(),
                version: ENGINE_VERSION.to_owned(),
                detail: format!("no binary matching digest `{pin}` found in cache or search paths"),
            });
        }

        // No explicit pin: prefer a cached entry recorded by `current.digest`
        // if present and verify it, unless a search path supplies the binary.
        for dir in search_dirs {
            let candidate = dir.join(&filename);
            if candidate.is_file() {
                return self.install_from_path(spec, ENGINE_VERSION, None, &candidate);
            }
        }
        let record_path = self.current_digest_path(spec, ENGINE_VERSION);
        if record_path.is_file() {
            let raw =
                std::fs::read_to_string(&record_path).map_err(|source| SinkProcessError::Io {
                    context: format!("reading cached digest `{}`", record_path.display()),
                    source,
                })?;
            let recorded = Sha256Digest::parse(&raw)?;
            return self.resolve_verified(spec, ENGINE_VERSION, &recorded);
        }

        Err(SinkProcessError::NotFound {
            binary: spec.binary_name.to_owned(),
            version: ENGINE_VERSION.to_owned(),
            detail: format!(
                "install `{filename}` at version `{ENGINE_VERSION}` or set `{ENV_PROCESS_DIR}`"
            ),
        })
    }
}

/// Default search directories for first-party Sink process binaries:
/// `GOODFETCH_SINK_PROCESS_DIR` (when set), followed by the directory holding
/// the current executable (plus its parent directory for `target/debug/deps`
/// test binaries).
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "reads process executable location and optional override env var during Sink startup"
)]
pub fn default_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(override_dir) = std::env::var(ENV_PROCESS_DIR)
        && !override_dir.trim().is_empty()
    {
        dirs.push(PathBuf::from(override_dir));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        dirs.push(parent.to_path_buf());
        if parent.file_name().is_some_and(|name| name == "deps")
            && let Some(grandparent) = parent.parent()
        {
            dirs.push(grandparent.to_path_buf());
        }
    }
    dirs
}

fn ensure_engine_version(binary: &str, version: &str) -> Result<(), SinkProcessError> {
    if version != ENGINE_VERSION {
        return Err(SinkProcessError::VersionMismatch {
            binary: binary.to_owned(),
            expected: ENGINE_VERSION.to_owned(),
            actual: version.to_owned(),
        });
    }
    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "setting executable mode on newly cached sink process binary on blocking thread"
)]
fn set_executable(path: &Path) -> Result<(), SinkProcessError> {
    use std::os::unix::fs::PermissionsExt as _;
    let perms = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|source| SinkProcessError::Io {
        context: format!("chmod 0755 on `{}`", path.display()),
        source,
    })
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), SinkProcessError> {
    Ok(())
}

/// Parameters to launch a verified first-party Sink process behind
/// [`SinkProcessSink`].
pub struct SinkProcessLaunch {
    /// Configured Sink name (`sinks.<name>`).
    pub name: String,
    /// Verified, digest-cached binary to spawn.
    pub binary: CachedSinkProcess,
    /// Resolved destination URI / connection string (kept in [`SecretString`]).
    pub destination: SecretString,
    /// Target collection / table name.
    pub target: String,
    /// Optional explicit database / namespace name.
    pub database: Option<String>,
    /// Write mode (`append`, `upsert`, `insert_only`, `replace`, `history`).
    pub mode: WriteMode,
    /// Optional key fields for keyed write modes.
    pub key: Option<Vec<String>>,
    /// Clock for `timeout.sink_write` deadlines and Plugin accounting.
    pub clock: Clock,
    /// Per-write timeout (`timeout.sink_write`, ADR 0080).
    pub write_timeout: Duration,
    /// Layer that set this Sink entry.
    pub layer: SettingsLayer,
    /// Run redaction masks applied to any stderr diagnostic lines.
    pub masks: Masks,
    /// Optional Run Plugin accounting (`plugin_calls`, `plugin_time`, trace).
    pub accounts: Option<SinkAccounts>,
    /// Optional lease bounding calls to the owning Run.
    pub lease: Option<Arc<dyn LeaseCheck>>,
}

impl fmt::Debug for SinkProcessLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SinkProcessLaunch")
            .field("name", &self.name)
            .field("binary", &self.binary.spec.binary_name)
            .field("version", &self.binary.version)
            .field("digest", &self.binary.digest)
            .field("destination", &"<redacted>")
            .field("target", &self.target)
            .field("database", &self.database)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// First-party Sink process driver adapter: verifies the binary's SHA-256
/// digest, launches it inside a tracked [`PluginProcess`] group speaking
/// ADR 0033's `sink.*` JSON-RPC protocol over stdio, and implements
/// [`Primitives`] so `Driver<SinkProcessSink>` owns retries, delivery IDs,
/// epochs, dead letters, and Guarantee-class enforcement.
pub struct SinkProcessSink {
    name: String,
    inner: PluginSink,
    digest: Sha256Digest,
    version: String,
    owner: TaskOwner,
}

impl fmt::Debug for SinkProcessSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SinkProcessSink")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

impl Drop for SinkProcessSink {
    fn drop(&mut self) {
        self.owner.cancel();
    }
}

impl SinkProcessSink {
    /// Re-verifies `config.binary`'s SHA-256 digest and version, spawns the
    /// Sink process in a tracked [`PluginProcess`] group under `parent`, and
    /// wires it into [`PluginInstance`] + [`PluginSink`].
    ///
    /// # Errors
    ///
    /// Refuses any version or digest mismatch before spawning, or returns
    /// [`SinkProcessError::SpawnFailed`] when the OS cannot start the binary.
    pub fn start(
        parent: &TaskStarter,
        config: SinkProcessLaunch,
    ) -> Result<Self, SinkProcessError> {
        config.binary.verify()?;

        let manifest = manifest_for(config.binary.spec, &config.binary.version);
        let child_owner = parent.child();
        let settings = resolved_default_settings();
        let fetch = Arc::new(
            PluginFetch::of(
                &settings,
                config.binary.spec.binary_name,
                config.clock,
                child_owner.blocking_threads(),
            )
            .expect("invariant: default Foxhound settings construct PluginFetch"),
        );

        let mut command = Command::new(&config.binary.path);
        command.env_clear();
        command.env(COOKIE_VARIABLE, COOKIE);
        command.env(ENV_DESTINATION, config.destination.expose_secret());
        command.env(ENV_TARGET, &config.target);
        if let Some(ref db) = config.database {
            command.env(ENV_DATABASE, db);
        }
        #[cfg(windows)]
        #[expect(
            clippy::disallowed_methods,
            reason = "Windows Winsock requires SYSTEMROOT in a cleared child environment"
        )]
        if let Ok(sysroot) = std::env::var("SYSTEMROOT") {
            command.env("SYSTEMROOT", sysroot);
        }

        let work_dir = config
            .binary
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let (mut process, piped) =
            PluginProcess::start_command(command, work_dir, config.binary.path.clone()).map_err(
                |source| SinkProcessError::SpawnFailed {
                    binary: config.binary.spec.binary_name.to_owned(),
                    source,
                },
            )?;

        let (instance, mut peer) = PluginInstance::start_in_memory(
            &child_owner,
            InMemoryPlugin {
                manifest,
                product: Product::Foxhound,
                fetch,
                clock: config.clock,
                spend: None,
            },
            Scope::Task(None),
        );

        let mut child_stdin = piped.stdin;
        let mut child_stdout = piped.stdout;
        let child_stderr = piped.stderr;

        child_owner.spawn(async move {
            let _ = tokio::io::copy(&mut peer.from_engine, &mut child_stdin).await;
        });
        child_owner.spawn(async move {
            let _ = tokio::io::copy(&mut child_stdout, &mut peer.to_engine).await;
        });

        let sink_name_stderr = config.name.clone();
        let masks = config.masks;
        child_owner.spawn(async move {
            let mut lines = BufReader::new(child_stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let masked = masks.apply(&line, MaskScope::Kept);
                tracing::debug!(sink = %sink_name_stderr, stderr = %masked, "sink process diagnostic");
            }
        });

        let shutdown = child_owner.token().clone();
        child_owner.spawn(async move {
            tokio::select! {
                () = shutdown.cancelled() => {
                    process.kill_group().await;
                }
                _ = process.ended() => {}
            }
        });

        let resolved = RunKindPlugin::Process {
            instance,
            confinement: PluginConfinement::Full,
        };
        let mut inner = PluginSink::from_resolved(
            &config.name,
            resolved,
            config.mode,
            config.key,
            config.clock,
        )
        .with_write_timeout(config.write_timeout, config.layer);
        if let Some(accounts) = config.accounts {
            inner = inner.with_accounts(accounts);
        }
        if let Some(lease) = config.lease {
            inner = inner.with_lease(lease);
        }

        Ok(Self {
            name: config.name,
            inner,
            digest: config.binary.digest,
            version: config.binary.version,
            owner: child_owner,
        })
    }

    /// Verified SHA-256 digest of the running Sink process executable.
    #[must_use]
    pub const fn digest(&self) -> &Sha256Digest {
        &self.digest
    }

    /// Release version of the running Sink process executable.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns a sensible default write timeout ([`DEFAULT_WRITE_TIMEOUT`]).
    #[must_use]
    pub const fn default_write_timeout() -> Duration {
        DEFAULT_WRITE_TIMEOUT
    }
}

impl Primitives for SinkProcessSink {
    type Error = PluginSinkError;

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Self::Error> {
        self.inner.probe(run)
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Self::Error> {
        self.inner.write(batch)
    }

    fn write_with_timeout(
        &mut self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, Self::Error> {
        self.inner.write_with_timeout(batch, timeout)
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, Self::Error> {
        self.inner.finish(run)
    }

    fn dedup_window(&self) -> Option<Duration> {
        self.inner.dedup_window()
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        map_sink_process_failure(&self.name, error)
    }
}

/// Maps any [`PluginSinkError`] returned by a first-party Sink process into
/// the driver's [`Failure`] enum (ADR 0127), logging unrecognized failures at
/// `warn` and marking them [`crate::contract::FailureKind::Unrecognized`]
/// (which the driver counts as transient).
#[must_use]
pub fn map_sink_process_failure(sink_name: &str, error: PluginSinkError) -> Failure {
    map_plugin_failure(sink_name, error)
}

fn manifest_for(spec: SinkProcessSpec, version: &str) -> PluginManifest {
    let raw = json!({
        "manifest_version": "0.1",
        "name": spec.binary_name,
        "version": version,
        "kinds": ["sink"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": spec.executable_filename(),
        "network_level": "direct",
    })
    .to_string();
    PluginManifest::read(raw.as_bytes())
        .expect("invariant: first-party sink process manifest is valid")
}

fn resolved_default_settings() -> Resolved {
    resolve(&Layers::default(), Product::Foxhound, Product::Foxhound)
        .expect("invariant: default Foxhound settings resolve")
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests create temporary cache directories and tamper with cached bytes"
)]
mod tests {
    use std::time::Duration;

    use goodfetch_engine::CallError;
    use goodfetch_protocol::connection::DEADLINE_EXCEEDED;
    use goodfetch_protocol::foxhound::sink::{SINK_HANDLER_FAILED, SINK_UNAVAILABLE, SinkType};
    use goodfetch_protocol::plugin::approvals::PLUGIN_NOT_ALLOWED;
    use goodfetch_protocol::usage::LIMIT_REACHED;
    use rstest::rstest;
    use serde_json::json;

    use super::{
        ENGINE_VERSION, Sha256Digest, SinkProcessCache, SinkProcessError, first_party_sink_process,
        map_sink_process_failure,
    };
    use crate::contract::FailureKind;
    use crate::plugin_sink::PluginSinkError;

    #[test]
    fn mongodb_is_registered_as_first_party_sink_process() {
        let spec = first_party_sink_process(SinkType::Mongodb).expect("mongodb spec");
        assert_eq!(spec.binary_name, "goodfetch-plugin-sink-mongodb");
        assert_eq!(spec.default_target, "records");
        assert!(first_party_sink_process(SinkType::Postgres).is_none());
    }

    #[test]
    fn sha256_digest_validates_format() {
        let good = Sha256Digest::of_bytes(b"hello-sink");
        assert_eq!(Sha256Digest::parse(good.as_str()).unwrap(), good);
        assert!(Sha256Digest::parse("md5:1234").is_err());
        assert!(Sha256Digest::parse("sha256:short").is_err());
        assert!(
            Sha256Digest::parse(
                "sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            )
            .is_err()
        );
    }

    #[test]
    fn cache_installs_by_digest_and_refuses_mismatch_or_tampering() {
        let temp = tempfile::tempdir().unwrap();
        let cache = SinkProcessCache::new(temp.path());
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let payload = b"#!/bin/sh\necho fake-sink\n";
        let expected = Sha256Digest::of_bytes(payload);
        let wrong = Sha256Digest::of_bytes(b"different-bytes");

        // Wrong version is refused before caching.
        let bad_ver = cache
            .install_bytes(spec, "99.99.99", &expected, payload)
            .unwrap_err();
        assert!(matches!(bad_ver, SinkProcessError::VersionMismatch { .. }));

        // Wrong digest is refused before caching.
        let bad_digest = cache
            .install_bytes(spec, ENGINE_VERSION, &wrong, payload)
            .unwrap_err();
        assert!(matches!(
            bad_digest,
            SinkProcessError::DigestMismatch { .. }
        ));
        assert!(!cache.entry_path(spec, ENGINE_VERSION, &wrong).exists());

        // Matching version + digest installs cleanly and resolves verified.
        let installed = cache
            .install_bytes(spec, ENGINE_VERSION, &expected, payload)
            .unwrap();
        assert_eq!(installed.version, ENGINE_VERSION);
        assert_eq!(installed.digest, expected);
        let resolved = cache
            .resolve_verified(spec, ENGINE_VERSION, &expected)
            .unwrap();
        assert_eq!(resolved.path, installed.path);

        // Tampering with the cached file on disk causes DigestMismatch on resolve and verify.
        std::fs::write(&installed.path, b"tampered-binary").unwrap();
        let tampered_resolve = cache
            .resolve_verified(spec, ENGINE_VERSION, &expected)
            .unwrap_err();
        assert!(matches!(
            tampered_resolve,
            SinkProcessError::DigestMismatch { .. }
        ));
        let tampered_verify = installed.verify().unwrap_err();
        assert!(matches!(
            tampered_verify,
            SinkProcessError::DigestMismatch { .. }
        ));
    }

    #[rstest]
    #[case::transient("transient", FailureKind::Transient)]
    #[case::quota("quota_exhausted", FailureKind::QuotaExhausted)]
    #[case::rejected("rejected_records", FailureKind::RejectedRecords)]
    #[case::auth("auth", FailureKind::Auth)]
    #[case::gone("gone", FailureKind::Gone)]
    #[case::permanent("permanent", FailureKind::Permanent)]
    #[case::unrecognized("unrecognized", FailureKind::Unrecognized)]
    #[case::unknown_string("brand_new_vendor_code", FailureKind::Unrecognized)]
    fn map_sink_process_failure_translates_structured_kinds(
        #[case] wire_kind: &str,
        #[case] expected: FailureKind,
    ) {
        let call_err = CallError::new(
            &SINK_HANDLER_FAILED,
            "MongoDB sink failed",
            &json!({
                "sink_failure_kind": wire_kind,
                "reason": "diagnostic detail",
                "retry_after_ms": 2500,
            }),
        );
        let mapped = map_sink_process_failure("mongo", PluginSinkError::Call(call_err));
        assert_eq!(mapped.kind(), expected);
        if matches!(
            expected,
            FailureKind::Transient | FailureKind::QuotaExhausted
        ) {
            assert_eq!(mapped.retry_after(), Some(Duration::from_millis(2500)));
        } else {
            assert_eq!(mapped.retry_after(), None);
        }
    }

    #[test]
    fn map_sink_process_failure_handles_transport_and_policy_errors() {
        let timeout = CallError::new(&DEADLINE_EXCEEDED, "timed out", &json!({}));
        assert_eq!(
            map_sink_process_failure("mongo", PluginSinkError::Call(timeout)).kind(),
            FailureKind::Transient
        );
        let limit = CallError::new(&LIMIT_REACHED, "rate limited", &json!({}));
        assert_eq!(
            map_sink_process_failure("mongo", PluginSinkError::Call(limit)).kind(),
            FailureKind::QuotaExhausted
        );
        let policy = CallError::new(&PLUGIN_NOT_ALLOWED, "digest mismatch", &json!({}));
        assert_eq!(
            map_sink_process_failure("mongo", PluginSinkError::Call(policy)).kind(),
            FailureKind::Permanent
        );
        let unavail = CallError::new(&SINK_UNAVAILABLE, "process exited", &json!({}));
        assert_eq!(
            map_sink_process_failure("mongo", PluginSinkError::Call(unavail)).kind(),
            FailureKind::Transient
        );
        assert_eq!(
            map_sink_process_failure("mongo", PluginSinkError::Rejected("bad".into())).kind(),
            FailureKind::RejectedRecords
        );
    }
}
