//! First-party Sink processes (ADRs 0026, 0033, 0067 and 0127; issue 1176):
//! destinations the main Goodfetch binary does not carry are served by one
//! first-party executable crate under `crates/foxhound/sinks/` per destination,
//! speaking ADR 0033's `sink.*` JSON-RPC protocol over stdio, released at the
//! engine's version, and cached and verified by SHA-256 digest before launch.
//!
//! This module provides the reusable resolution, digest cache, process
//! lifecycle, and ADR 0127 failure-mapping layer shared by MongoDB (`#1176`)
//! and every first-party Sink process that follows (`#1179+`).
//!
//! Size: one cohesive first-party Sink process host layer — spec registry,
//! symlink-safe content-addressed digest cache, verified launch/lifecycle
//! adapter, and ADR 0127 failure mapping.

use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::mask::{Masks, Scope as MaskScope};
use goodfetch_engine::plugin_gate::PluginFetch;
use goodfetch_engine::plugin_host::instance::{
    InMemoryPeer, InMemoryPlugin, InstanceHooks, PluginInstance, Scope,
};
use goodfetch_engine::plugin_host::process::{PipedProcess, PluginProcess};
use goodfetch_engine::plugin_kinds::run_plugins::RunKindPlugin;
use goodfetch_engine::settings::{Layers, Resolved, resolve};
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_protocol::catalog::Product;
pub use goodfetch_protocol::foxhound::sink::{ENV_DATABASE, ENV_DESTINATION, ENV_TARGET};
use goodfetch_protocol::foxhound::sink::{SinkType, WriteMode};
use goodfetch_protocol::plugin::approvals::{
    NotAllowedReason, PLUGIN_NOT_ALLOWED, PluginNotAllowedDetails,
};
use goodfetch_protocol::plugin::{COOKIE, COOKIE_VARIABLE, PluginManifest};
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_protocol::settings::SettingsLayer;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

mod cleanup;

use self::cleanup::CleanupDecision;
use crate::contract::{Batch, Failure, Primitives, Probe, RunCopy, Written};
use crate::plugin_sink::{PluginSink, PluginSinkError, SinkAccounts, map_plugin_failure};
use crate::throughput::DEFAULT_WRITE_TIMEOUT;

/// Engine release version matched by every first-party Sink process (ADR 0026).
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Optional environment variable pointing to a directory containing built
/// first-party Sink process binaries (used in development and tests).
pub const ENV_PROCESS_DIR: &str = "GOODFETCH_SINK_PROCESS_DIR";

/// Streaming buffer size used when hashing Sink process executables.
const HASH_CHUNK_BYTES: usize = 16 * 1024;
/// Maximum retained bytes per stderr diagnostic line from a Sink process.
/// Overflow bytes through the next `\n` are drained without allocating so a
/// noisy child cannot OOM the host or deadlock on a full stderr pipe.
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
/// Maximum retries when allocating a unique temporary filename or work dir.
const MAX_UNIQUE_ATTEMPTS: usize = 32;

#[expect(
    clippy::disallowed_types,
    reason = "monotonic temp-file and work-dir suffix counter never participates in lock ordering (ADR 0060)"
)]
static UNIQUE_PATH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Static descriptor for one first-party Sink process executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkProcessSpec {
    sink_type: SinkType,
    binary_name: &'static str,
    default_target: &'static str,
}

impl SinkProcessSpec {
    /// The catalog [`SinkType`] served by this executable.
    #[must_use]
    pub const fn sink_type(self) -> SinkType {
        self.sink_type
    }

    /// Binary / crate name (e.g. `"goodfetch-plugin-sink-mongodb"`).
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        self.binary_name
    }

    /// Default target collection / table name when `sinks.<name>.target` is unset.
    #[must_use]
    pub const fn default_target(self) -> &'static str {
        self.default_target
    }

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
        Self::from_hasher(Sha256::new_with_prefix(bytes))
    }

    fn from_hasher(hasher: Sha256) -> Self {
        let digest = hasher.finalize();
        let mut out = String::with_capacity("sha256:".len() + 64);
        out.push_str("sha256:");
        for byte in digest {
            let _ = write!(out, "{byte:02x}");
        }
        Self(out)
    }

    fn of_reader(reader: &mut impl io::Read, context: &str) -> Result<Self, SinkProcessError> {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; HASH_CHUNK_BYTES];
        loop {
            let read = reader
                .read(&mut buf)
                .map_err(|source| SinkProcessError::Io {
                    context: context.to_owned(),
                    source,
                })?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
        }
        Ok(Self::from_hasher(hasher))
    }

    /// Computes the SHA-256 digest of the regular non-symlink file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`SinkProcessError::Io`] when `path` contains `..`, is a
    /// symlink or non-regular file, or cannot be read.
    pub fn of_file(path: &Path) -> Result<Self, SinkProcessError> {
        validate_no_parent_dir(path, "sink process binary path")?;
        let context = format!("reading sink process binary `{}`", path.display());
        let mut file = open_regular_nofollow(path, &context)?;
        Self::of_reader(&mut file, &context)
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
#[non_exhaustive]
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
    spec: SinkProcessSpec,
    version: String,
    digest: Sha256Digest,
    path: PathBuf,
    cache_root: PathBuf,
}

impl CachedSinkProcess {
    /// Descriptor of the Sink process.
    #[must_use]
    pub const fn spec(&self) -> SinkProcessSpec {
        self.spec
    }

    /// Release version verified to equal [`ENGINE_VERSION`].
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Verified SHA-256 digest of the executable on disk.
    #[must_use]
    pub const fn digest(&self) -> &Sha256Digest {
        &self.digest
    }

    /// Path to the cached executable inside its digest cache.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Root directory of the cache owning this cached binary.
    #[must_use]
    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    /// Re-verifies that `self.version == ENGINE_VERSION`, that `self.path`
    /// stays inside `self.cache_root` with no symlink components, and that the
    /// opened descriptor's bytes still match `self.digest`, refusing any
    /// tampering or corruption with [`SinkProcessError::DigestMismatch`].
    ///
    /// # Errors
    ///
    /// [`SinkProcessError::VersionMismatch`], [`SinkProcessError::DigestMismatch`],
    /// or [`SinkProcessError::Io`].
    pub fn verify(&self) -> Result<(), SinkProcessError> {
        let _file = self.verify_and_open()?;
        Ok(())
    }

    /// Re-verifies version, cache-root containment, symlink-free path, and
    /// SHA-256 digest directly on an `O_NOFOLLOW`-opened descriptor, returning
    /// the open [`File`] so Linux can execute `/proc/self/fd/<n>` without a
    /// path-based TOCTOU window.
    fn verify_and_open(&self) -> Result<File, SinkProcessError> {
        ensure_engine_version(self.spec.binary_name, &self.version)?;
        verify_contained_file(&self.cache_root, &self.path)?;
        let context = format!("verifying cached sink binary `{}`", self.path.display());
        let mut file = open_regular_nofollow(&self.path, &context)?;
        let actual = Sha256Digest::of_reader(&mut file, &context)?;
        if actual != self.digest {
            return Err(SinkProcessError::DigestMismatch {
                binary: self.spec.binary_name.to_owned(),
                expected: self.digest.clone(),
                actual,
            });
        }
        let _ = file.seek(SeekFrom::Start(0));
        Ok(file)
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
    /// then atomically caches `bytes` inside `0o700` private directories with
    /// `0o700` executable permissions and an atomic `0o600` `current.digest`.
    ///
    /// # Errors
    ///
    /// Refuses version mismatches ([`SinkProcessError::VersionMismatch`]),
    /// digest mismatches ([`SinkProcessError::DigestMismatch`]), and path
    /// traversal or symlink hazards ([`SinkProcessError::Io`]) without writing
    /// the binary into the cache.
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
        let parent =
            create_private_cache_dirs(&self.root, &[spec.binary_name, version, expected.hex()])?;
        let filename = spec.executable_filename();
        let dest = parent.join(&filename);
        write_atomic_file(&parent, &dest, &filename, bytes, 0o700)?;

        let version_dir = self.root.join(spec.binary_name).join(version);
        let digest_record = version_dir.join("current.digest");
        let digest_payload = format!("{}\n", expected.as_str());
        write_atomic_file(
            &version_dir,
            &digest_record,
            "current.digest",
            digest_payload.as_bytes(),
            0o600,
        )?;

        Ok(CachedSinkProcess {
            spec,
            version: version.to_owned(),
            digest: expected.clone(),
            path: dest,
            cache_root: self.root.clone(),
        })
    }

    /// Reads a regular non-symlink candidate binary from `source`, verifies its
    /// version and optional `expected` digest (refusing any mismatch), and
    /// installs it into the digest cache.
    ///
    /// # Errors
    ///
    /// [`SinkProcessError::VersionMismatch`], [`SinkProcessError::DigestMismatch`],
    /// or [`SinkProcessError::Io`].
    pub fn install_from_path(
        &self,
        spec: SinkProcessSpec,
        version: &str,
        expected: Option<&Sha256Digest>,
        source: &Path,
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        ensure_engine_version(spec.binary_name, version)?;
        validate_no_parent_dir(source, "candidate sink binary path")?;
        let context = format!("reading candidate sink binary `{}`", source.display());
        let mut file = open_regular_nofollow(source, &context)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| SinkProcessError::Io {
                context,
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
    /// symlink-free containment and on-disk SHA-256 digest before returning it.
    ///
    /// # Errors
    ///
    /// Returns [`SinkProcessError::NotFound`] if absent,
    /// [`SinkProcessError::VersionMismatch`] if `version != ENGINE_VERSION`,
    /// [`SinkProcessError::DigestMismatch`] if the cached binary was modified,
    /// or [`SinkProcessError::Io`] on symlink / traversal hazards.
    pub fn resolve_verified(
        &self,
        spec: SinkProcessSpec,
        version: &str,
        expected: &Sha256Digest,
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        ensure_engine_version(spec.binary_name, version)?;
        validate_no_parent_dir(&self.root, "sink process cache root")?;
        let path = self.entry_path(spec, version, expected);
        verify_existing_cache_ancestors(&self.root, &path)?;
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SinkProcessError::NotFound {
                    binary: spec.binary_name.to_owned(),
                    version: version.to_owned(),
                    detail: format!("not cached for digest `{expected}`"),
                });
            }
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("inspecting cached sink binary `{}`", path.display()),
                    source,
                });
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(invalid_path_error(
                        format!("inspecting cached sink binary `{}`", path.display()),
                        "refusing symlink or non-regular file in sink process cache",
                    ));
                }
            }
        }
        let cached = CachedSinkProcess {
            spec,
            version: version.to_owned(),
            digest: expected.clone(),
            path,
            cache_root: self.root.clone(),
        };
        cached.verify()?;
        Ok(cached)
    }

    /// Resolves a verified first-party Sink process for [`ENGINE_VERSION`]:
    /// 1. When `expected_digest` is pinned, first checks the cache (refusing
    ///    any corrupted or symlinked entry immediately), then checks
    ///    `search_dirs` and caches only if the SHA-256 matches `expected_digest`.
    /// 2. When no explicit pin is supplied, first checks the cache's
    ///    `current.digest` (refusing any tampered digest or cached binary
    ///    without ever overwriting it from `search_dirs`), falling back to
    ///    `search_dirs` only when no `current.digest` exists yet (or when the
    ///    recorded digest's binary is absent, in which case any search-dir
    ///    candidate must still match the recorded digest).
    ///
    /// # Errors
    ///
    /// [`SinkProcessError::DigestMismatch`], [`SinkProcessError::NotFound`],
    /// [`SinkProcessError::InvalidDigest`], or [`SinkProcessError::Io`].
    pub fn resolve_from_search_paths(
        &self,
        spec: SinkProcessSpec,
        expected_digest: Option<&Sha256Digest>,
        search_dirs: &[PathBuf],
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        validate_no_parent_dir(&self.root, "sink process cache root")?;
        let filename = spec.executable_filename();
        if let Some(pin) = expected_digest {
            return self.resolve_pinned(spec, pin, &filename, search_dirs);
        }

        // No explicit pin: check `current.digest` first and never overwrite a
        // tampered digest or tampered cached binary from `search_dirs`.
        let record_path = self.current_digest_path(spec, ENGINE_VERSION);
        verify_existing_cache_ancestors(&self.root, &record_path)?;
        match fs::symlink_metadata(&record_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(invalid_path_error(
                        format!("reading cached digest `{}`", record_path.display()),
                        "refusing symlink or non-regular current.digest",
                    ));
                }
                verify_contained_file(&self.root, &record_path)?;
                let context = format!("reading cached digest `{}`", record_path.display());
                let mut file = open_regular_nofollow(&record_path, &context)?;
                let mut raw = String::new();
                file.read_to_string(&mut raw)
                    .map_err(|source| SinkProcessError::Io { context, source })?;
                let recorded = Sha256Digest::parse(&raw)?;
                return self.resolve_pinned(spec, &recorded, &filename, search_dirs);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("inspecting cached digest `{}`", record_path.display()),
                    source,
                });
            }
        }

        if let Some(candidate) = find_search_candidate(search_dirs, &filename)? {
            return self.install_from_path(spec, ENGINE_VERSION, None, &candidate);
        }

        Err(SinkProcessError::NotFound {
            binary: spec.binary_name.to_owned(),
            version: ENGINE_VERSION.to_owned(),
            detail: format!(
                "install `{filename}` at version `{ENGINE_VERSION}` or set `{ENV_PROCESS_DIR}`"
            ),
        })
    }

    fn resolve_pinned(
        &self,
        spec: SinkProcessSpec,
        pin: &Sha256Digest,
        filename: &str,
        search_dirs: &[PathBuf],
    ) -> Result<CachedSinkProcess, SinkProcessError> {
        match self.resolve_verified(spec, ENGINE_VERSION, pin) {
            Ok(cached) => return Ok(cached),
            Err(SinkProcessError::NotFound { .. }) => {}
            Err(other) => return Err(other),
        }
        if let Some(candidate) = find_search_candidate(search_dirs, filename)? {
            return self.install_from_path(spec, ENGINE_VERSION, Some(pin), &candidate);
        }
        Err(SinkProcessError::NotFound {
            binary: spec.binary_name.to_owned(),
            version: ENGINE_VERSION.to_owned(),
            detail: format!("no binary matching digest `{pin}` found in cache or search paths"),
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
    default_search_dirs_with(
        std::env::var(ENV_PROCESS_DIR).ok().as_deref(),
        std::env::current_exe().ok().as_deref(),
    )
}

fn default_search_dirs_with(override_dir: Option<&str>, executable: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(override_dir) = override_dir
        && !override_dir.trim().is_empty()
    {
        dirs.push(PathBuf::from(override_dir));
    }
    if let Some(exe) = executable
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

fn invalid_path_error(context: impl Into<String>, message: &'static str) -> SinkProcessError {
    SinkProcessError::Io {
        context: context.into(),
        source: io::Error::new(io::ErrorKind::InvalidInput, message),
    }
}

fn validate_no_parent_dir(path: &Path, label: &str) -> Result<(), SinkProcessError> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(invalid_path_error(
            format!("validating {label} `{}`", path.display()),
            "refusing path containing parent-directory (`..`) traversal",
        ));
    }
    Ok(())
}

fn is_safe_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(['/', '\\', '\0'])
}

fn verify_dir_no_symlink(dir: &Path) -> Result<(), SinkProcessError> {
    let meta = fs::symlink_metadata(dir).map_err(|source| SinkProcessError::Io {
        context: format!("inspecting directory `{}`", dir.display()),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(invalid_path_error(
            format!("inspecting directory `{}`", dir.display()),
            "refusing symlink or non-directory in sink process cache",
        ));
    }
    Ok(())
}

fn verify_existing_cache_ancestors(
    cache_root: &Path,
    target: &Path,
) -> Result<(), SinkProcessError> {
    validate_no_parent_dir(cache_root, "sink process cache root")?;
    validate_no_parent_dir(target, "sink process cache entry")?;
    let rel = target.strip_prefix(cache_root).map_err(|_| {
        invalid_path_error(
            format!(
                "checking cache containment of `{}` under `{}`",
                target.display(),
                cache_root.display()
            ),
            "path escapes sink process cache root",
        )
    })?;

    match fs::symlink_metadata(cache_root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(SinkProcessError::Io {
                context: format!("inspecting cache root `{}`", cache_root.display()),
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(invalid_path_error(
                    format!("inspecting cache root `{}`", cache_root.display()),
                    "refusing symlink or non-directory cache root",
                ));
            }
        }
    }

    let mut cur = cache_root.to_path_buf();
    let Some(rel_parent) = rel.parent() else {
        return Ok(());
    };
    for comp in rel_parent.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("inspecting cache ancestor `{}`", cur.display()),
                    source,
                });
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(invalid_path_error(
                        format!("inspecting cache ancestor `{}`", cur.display()),
                        "refusing symlink or non-directory in sink process cache",
                    ));
                }
            }
        }
    }
    Ok(())
}

enum ContainmentError {
    #[cfg(windows)]
    Retryable(SinkProcessError),
    Fatal(SinkProcessError),
}

#[cfg(any(windows, test))]
fn is_windows_ntfs_deleted_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    let has_windows_root = raw.starts_with(r"\\?\")
        || raw.starts_with(r"\\.\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'));
    if !has_windows_root {
        return false;
    }

    let mut saw_extend = false;
    let mut saw_deleted = false;
    for part in raw.split(['\\', '/']).filter(|part| !part.is_empty()) {
        if saw_deleted {
            return true;
        }
        if saw_extend && part.eq_ignore_ascii_case("$Deleted") {
            saw_deleted = true;
        } else {
            saw_extend = part.eq_ignore_ascii_case("$Extend");
        }
    }
    false
}

#[cfg(any(windows, test))]
fn is_windows_transient_verify_error(error: &io::Error) -> bool {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND)
        || is_windows_transient_rename_error(error)
}

#[cfg(windows)]
fn windows_retry_backoff(attempt: usize) -> Duration {
    let delay_ms = 5_u64
        .saturating_add(u64::try_from(attempt).unwrap_or(0) * 5)
        .min(25);
    Duration::from_millis(delay_ms)
}

fn classify_windows_verify_io_error(context: String, source: io::Error) -> ContainmentError {
    #[cfg(windows)]
    if is_windows_transient_verify_error(&source) {
        return ContainmentError::Retryable(SinkProcessError::Io { context, source });
    }
    ContainmentError::Fatal(SinkProcessError::Io { context, source })
}

fn verify_contained_file_once(cache_root: &Path, path: &Path) -> Result<(), ContainmentError> {
    validate_no_parent_dir(cache_root, "sink process cache root")
        .map_err(ContainmentError::Fatal)?;
    validate_no_parent_dir(path, "cached sink process path").map_err(ContainmentError::Fatal)?;
    verify_dir_no_symlink(cache_root).map_err(ContainmentError::Fatal)?;

    let rel = path.strip_prefix(cache_root).map_err(|_| {
        ContainmentError::Fatal(invalid_path_error(
            format!(
                "checking cache containment of `{}` under `{}`",
                path.display(),
                cache_root.display()
            ),
            "cached sink process path escapes cache root",
        ))
    })?;

    let mut cur = cache_root.to_path_buf();
    if let Some(rel_parent) = rel.parent() {
        for comp in rel_parent.components() {
            cur.push(comp);
            verify_dir_no_symlink(&cur).map_err(ContainmentError::Fatal)?;
        }
    }

    let meta = fs::symlink_metadata(path).map_err(|source| {
        classify_windows_verify_io_error(
            format!("inspecting cached file `{}`", path.display()),
            source,
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(ContainmentError::Fatal(invalid_path_error(
            format!("inspecting cached file `{}`", path.display()),
            "refusing symlink or non-regular file in sink process cache",
        )));
    }

    let canon_root = fs::canonicalize(cache_root).map_err(|source| {
        ContainmentError::Fatal(SinkProcessError::Io {
            context: format!("canonicalizing cache root `{}`", cache_root.display()),
            source,
        })
    })?;
    let canon_path = fs::canonicalize(path).map_err(|source| {
        classify_windows_verify_io_error(
            format!("canonicalizing cached file `{}`", path.display()),
            source,
        )
    })?;
    if !canon_path.starts_with(&canon_root) {
        let err = invalid_path_error(
            format!(
                "checking canonical containment of `{}` under `{}`",
                canon_path.display(),
                canon_root.display()
            ),
            "canonical cached file path escapes cache root",
        );
        #[cfg(windows)]
        if is_windows_ntfs_deleted_path(&canon_path) {
            return Err(ContainmentError::Retryable(err));
        }
        return Err(ContainmentError::Fatal(err));
    }
    Ok(())
}

#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "bounded retry for Windows NTFS POSIX-rename verification race runs on blocking threads"
)]
fn verify_contained_file(cache_root: &Path, path: &Path) -> Result<(), SinkProcessError> {
    const MAX_VERIFY_ATTEMPTS: usize = 20;

    let mut attempt = 0usize;
    loop {
        match verify_contained_file_once(cache_root, path) {
            Ok(()) => return Ok(()),
            Err(ContainmentError::Retryable(err)) => {
                if attempt + 1 >= MAX_VERIFY_ATTEMPTS {
                    return Err(err);
                }
                std::thread::sleep(windows_retry_backoff(attempt));
                attempt += 1;
            }
            Err(ContainmentError::Fatal(err)) => return Err(err),
        }
    }
}

#[cfg(not(windows))]
fn verify_contained_file(cache_root: &Path, path: &Path) -> Result<(), SinkProcessError> {
    verify_contained_file_once(cache_root, path).map_err(|ContainmentError::Fatal(err)| err)
}

#[expect(
    clippy::disallowed_methods,
    reason = "creating private cache directories runs on blocking threads"
)]
fn create_private_cache_dirs(root: &Path, segments: &[&str]) -> Result<PathBuf, SinkProcessError> {
    validate_no_parent_dir(root, "sink process cache root")?;
    match fs::symlink_metadata(root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(root).map_err(|source| SinkProcessError::Io {
                context: format!("creating sink process cache root `{}`", root.display()),
                source,
            })?;
            set_mode(root, 0o700)?;
        }
        Err(source) => {
            return Err(SinkProcessError::Io {
                context: format!("inspecting sink process cache root `{}`", root.display()),
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(invalid_path_error(
                    format!("inspecting sink process cache root `{}`", root.display()),
                    "refusing symlink or non-directory cache root",
                ));
            }
            set_mode(root, 0o700)?;
        }
    }

    let mut cur = root.to_path_buf();
    for seg in segments {
        if !is_safe_segment(seg) {
            return Err(invalid_path_error(
                format!("creating cache segment `{seg}`"),
                "unsafe path segment in sink process cache",
            ));
        }
        cur.push(seg);
        create_private_dir_step(&cur)?;
    }
    Ok(cur)
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::disallowed_methods,
        reason = "creating private directory runs on blocking threads"
    )
)]
fn create_private_dir_step(dir: &Path) -> Result<(), SinkProcessError> {
    #[cfg(unix)]
    let res = {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let res = fs::create_dir(dir);

    match res {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(source) => {
            return Err(SinkProcessError::Io {
                context: format!("creating sink process cache dir `{}`", dir.display()),
                source,
            });
        }
    }
    verify_dir_no_symlink(dir)?;
    set_mode(dir, 0o700)
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::disallowed_methods,
        reason = "creating private work directory runs on blocking threads"
    )
)]
fn create_private_work_dir(cache_root: &Path) -> Result<PathBuf, SinkProcessError> {
    let work_base = create_private_cache_dirs(cache_root, &[".work"])?;
    for _ in 0..MAX_UNIQUE_ATTEMPTS {
        let seq = UNIQUE_PATH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = work_base.join(format!("proc-{}-{seq}", std::process::id()));
        #[cfg(unix)]
        let res = {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new().mode(0o700).create(&dir)
        };
        #[cfg(not(unix))]
        let res = fs::create_dir(&dir);

        match res {
            Ok(()) => {
                set_mode(&dir, 0o700)?;
                return Ok(dir);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("creating sink process work dir `{}`", dir.display()),
                    source,
                });
            }
        }
    }
    Err(SinkProcessError::Io {
        context: format!(
            "allocating unique sink process work dir under `{}`",
            work_base.display()
        ),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique work directory attempts",
        ),
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "O_NOFOLLOW binary read runs on blocking threads"
)]
fn open_regular_nofollow(path: &Path, context: &str) -> Result<File, SinkProcessError> {
    let meta = fs::symlink_metadata(path).map_err(|source| SinkProcessError::Io {
        context: context.to_owned(),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(invalid_path_error(
            context,
            "refusing symlink or non-regular file",
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(|source| SinkProcessError::Io {
        context: context.to_owned(),
        source,
    })?;
    let opened_meta = file.metadata().map_err(|source| SinkProcessError::Io {
        context: context.to_owned(),
        source,
    })?;
    if !opened_meta.is_file() {
        return Err(invalid_path_error(
            context,
            "opened descriptor is not a regular file",
        ));
    }
    Ok(file)
}

#[expect(
    clippy::disallowed_methods,
    reason = "atomic cache file write runs on blocking threads"
)]
fn write_atomic_file(
    parent: &Path,
    target: &Path,
    prefix: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), SinkProcessError> {
    #[cfg(not(unix))]
    let _ = mode;
    if let Ok(meta) = fs::symlink_metadata(target)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(invalid_path_error(
            format!("writing `{}`", target.display()),
            "refusing to overwrite symlink or non-regular file in cache",
        ));
    }

    let mut created: Option<(PathBuf, File)> = None;
    for _ in 0..MAX_UNIQUE_ATTEMPTS {
        let seq = UNIQUE_PATH_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{prefix}.tmp.{}.{seq}", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(mode);
        }
        match opts.open(&tmp) {
            Ok(file) => {
                created = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("creating temporary cache file `{}`", tmp.display()),
                    source,
                });
            }
        }
    }

    let Some((tmp, mut file)) = created else {
        return Err(SinkProcessError::Io {
            context: format!("creating temporary cache file in `{}`", parent.display()),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted unique temporary cache filename attempts",
            ),
        });
    };

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    })();
    drop(file);

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(SinkProcessError::Io {
            context: format!("writing temporary cache file `{}`", tmp.display()),
            source,
        });
    }

    rename_atomic_file(&tmp, target, bytes)
}

#[cfg(any(windows, test))]
fn is_windows_transient_rename_error(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    error.kind() == io::ErrorKind::PermissionDenied
        || matches!(
            error.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

#[cfg(any(windows, test))]
fn target_matches_regular_bytes(target: &Path, expected: &[u8]) -> Result<bool, SinkProcessError> {
    let context = format!("verifying existing cache file `{}`", target.display());
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) if is_windows_transient_rename_error(&err) => return Ok(false),
        Err(source) => return Err(SinkProcessError::Io { context, source }),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(invalid_path_error(
            format!("writing `{}`", target.display()),
            "refusing to overwrite symlink or non-regular file in cache",
        ));
    }
    let expected_len = u64::try_from(expected.len()).unwrap_or(u64::MAX);
    if meta.len() != expected_len {
        return Ok(false);
    }
    let file = match open_regular_nofollow(target, &context) {
        Ok(file) => file,
        Err(SinkProcessError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound
                || is_windows_transient_rename_error(&source) =>
        {
            return Ok(false);
        }
        Err(err) => return Err(err),
    };
    let mut existing = Vec::with_capacity(expected.len());
    match file
        .take(expected_len.saturating_add(1))
        .read_to_end(&mut existing)
    {
        Ok(_) => Ok(existing.as_slice() == expected),
        Err(err) if is_windows_transient_rename_error(&err) => Ok(false),
        Err(source) => Err(SinkProcessError::Io { context, source }),
    }
}

#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "bounded retry for Windows NTFS sharing/rename contention runs on blocking threads"
)]
fn rename_atomic_file(tmp: &Path, target: &Path, bytes: &[u8]) -> Result<(), SinkProcessError> {
    const MAX_RENAME_ATTEMPTS: usize = 20;

    let mut last_error = None;
    for attempt in 0..MAX_RENAME_ATTEMPTS {
        // Avoid unnecessary NTFS POSIX-semantics unlinks when another thread
        // already installed identical regular-file bytes at `target`.
        match target_matches_regular_bytes(target, bytes) {
            Ok(true) => {
                let _ = fs::remove_file(tmp);
                return Ok(());
            }
            Ok(false) => {}
            Err(err) => {
                let _ = fs::remove_file(tmp);
                return Err(err);
            }
        }
        match fs::rename(tmp, target) {
            Ok(()) => return Ok(()),
            Err(source) if is_windows_transient_rename_error(&source) => {
                last_error = Some(source);
                if attempt + 1 < MAX_RENAME_ATTEMPTS {
                    std::thread::sleep(windows_retry_backoff(attempt));
                }
            }
            Err(source) => {
                let _ = fs::remove_file(tmp);
                return Err(SinkProcessError::Io {
                    context: format!(
                        "atomically moving `{}` into `{}`",
                        tmp.display(),
                        target.display()
                    ),
                    source,
                });
            }
        }
    }

    match target_matches_regular_bytes(target, bytes) {
        Ok(true) => {
            let _ = fs::remove_file(tmp);
            return Ok(());
        }
        Ok(false) => {}
        Err(err) => {
            let _ = fs::remove_file(tmp);
            return Err(err);
        }
    }

    let _ = fs::remove_file(tmp);
    let source = last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "exhausted atomic rename retry attempts",
        )
    });
    Err(SinkProcessError::Io {
        context: format!(
            "atomically moving `{}` into `{}`",
            tmp.display(),
            target.display()
        ),
        source,
    })
}

#[cfg(not(windows))]
#[expect(
    clippy::disallowed_methods,
    reason = "atomic cache file rename runs on blocking threads"
)]
fn rename_atomic_file(tmp: &Path, target: &Path, _bytes: &[u8]) -> Result<(), SinkProcessError> {
    if let Err(source) = fs::rename(tmp, target) {
        let _ = fs::remove_file(tmp);
        return Err(SinkProcessError::Io {
            context: format!(
                "atomically moving `{}` into `{}`",
                tmp.display(),
                target.display()
            ),
            source,
        });
    }
    Ok(())
}

fn find_search_candidate(
    search_dirs: &[PathBuf],
    filename: &str,
) -> Result<Option<PathBuf>, SinkProcessError> {
    for dir in search_dirs {
        let candidate = dir.join(filename);
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("inspecting search candidate `{}`", candidate.display()),
                    source,
                });
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(invalid_path_error(
                        format!("inspecting search candidate `{}`", candidate.display()),
                        "refusing symlink or non-regular sink process candidate",
                    ));
                }
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), SinkProcessError> {
    use std::os::unix::fs::PermissionsExt as _;
    let perms = fs::Permissions::from_mode(mode);
    fs::set_permissions(path, perms).map_err(|source| SinkProcessError::Io {
        context: format!("chmod 0{mode:o} on `{}`", path.display()),
        source,
    })
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallible `#[cfg(unix)] set_mode` signature"
)]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), SinkProcessError> {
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
            .field("binary", &self.binary.spec().binary_name())
            .field("version", &self.binary.version())
            .field("digest", &self.binary.digest())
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
    work_dir: PathBuf,
    confinement: PluginConfinement,
    pid: watch::Receiver<Option<u32>>,
    /// Cancels `child_owner` on drop without cancelling the parent `TaskStarter`.
    /// Ownership of `child_owner` stays with `supervise_generations` (spawned on
    /// `parent`) so `parent.stop().await` waits for child teardown, `PluginInstance`
    /// drain, and `work_dir` removal to finish before returning.
    cancel_child: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl fmt::Debug for SinkProcessSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SinkProcessSink")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("digest", &self.digest)
            .field("confinement", &self.confinement)
            .finish_non_exhaustive()
    }
}

impl Drop for SinkProcessSink {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel_child.take() {
            cancel();
        }
    }
}

impl SinkProcessSink {
    /// Asynchronously offloads `config.binary` SHA-256 verification (`O_NOFOLLOW`
    /// fd hash) and private `0o700` `work_dir` creation onto `parent`'s blocking
    /// pool, then spawns the verified Sink process on the async task's thread so
    /// Linux `PR_SET_PDEATHSIG` stays bound to a long-lived worker thread.
    ///
    /// # Errors
    ///
    /// Refuses any version, symlink, containment, or digest mismatch before
    /// spawning, or returns [`SinkProcessError::SpawnFailed`] when the OS
    /// cannot start the binary.
    pub async fn start_async(
        parent: &TaskStarter,
        config: SinkProcessLaunch,
    ) -> Result<Self, SinkProcessError> {
        let binary_for_verify = config.binary.clone();
        let (verified_file, work_dir) = parent
            .blocking(move || {
                let file = binary_for_verify.verify_and_open()?;
                let work_dir = create_private_work_dir(binary_for_verify.cache_root())?;
                Ok::<_, SinkProcessError>((file, work_dir))
            })
            .await?;

        Self::spawn_verified(parent, config, verified_file, work_dir)
    }

    /// Synchronously verifies `config.binary`'s SHA-256 digest and version,
    /// creates a private `0o700` work directory, and spawns the Sink process in
    /// a tracked [`PluginProcess`] group under `parent`.
    ///
    /// Prefer [`Self::start_async`] from async tasks so blocking file
    /// verification runs on `parent`'s blocking pool while spawning stays on
    /// the async worker thread.
    ///
    /// # Errors
    ///
    /// Refuses any version, symlink, containment, or digest mismatch before
    /// spawning, or returns [`SinkProcessError::SpawnFailed`] when the OS
    /// cannot start the binary.
    pub fn start(
        parent: &TaskStarter,
        config: SinkProcessLaunch,
    ) -> Result<Self, SinkProcessError> {
        let verified_file = config.binary.verify_and_open()?;
        let work_dir = create_private_work_dir(config.binary.cache_root())?;
        Self::spawn_verified(parent, config, verified_file, work_dir)
    }

    fn spawn_verified(
        parent: &TaskStarter,
        config: SinkProcessLaunch,
        verified_file: File,
        work_dir: PathBuf,
    ) -> Result<Self, SinkProcessError> {
        let manifest = manifest_for(config.binary.spec(), config.binary.version());
        let child_owner = parent.child();
        let settings = resolved_default_settings();
        let fetch = Arc::new(
            PluginFetch::of(
                &settings,
                config.binary.spec().binary_name(),
                config.clock,
                child_owner.blocking_threads(),
            )
            .expect("invariant: default Foxhound settings construct PluginFetch"),
        );

        let digest = config.binary.digest().clone();
        let version = config.binary.version().to_owned();
        let restart_cfg = SinkProcessRestartConfig {
            name: config.name.clone(),
            binary: config.binary,
            destination: config.destination,
            target: config.target,
            database: config.database,
            work_dir: work_dir.clone(),
            masks: config.masks,
            clock: config.clock,
        };

        let command = build_sink_process_command(&restart_cfg, &verified_file);
        let started = PluginProcess::start_command(
            command,
            work_dir.clone(),
            restart_cfg.binary.path().to_path_buf(),
        );
        // Verified descriptor is no longer needed once `fork`/`exec` ran.
        drop(verified_file);

        let (first_process, first_piped) = match started {
            Ok(pair) => pair,
            Err(source) => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "cleaning up freshly created private work_dir on spawn failure"
                )]
                let _ = fs::remove_dir_all(&work_dir);
                return Err(SinkProcessError::SpawnFailed {
                    binary: restart_cfg.binary.spec().binary_name().to_owned(),
                    source,
                });
            }
        };

        let (pid_tx, pid_rx) = watch::channel(first_process.pid());
        let (instance, peers_rx) = PluginInstance::start_in_memory_restarting(
            &child_owner,
            InMemoryPlugin {
                manifest,
                product: Product::Foxhound,
                fetch,
                clock: config.clock,
                spend: None,
            },
            Scope::Task(None),
            InstanceHooks::default(),
        );

        let child_token = child_owner.token().clone();
        let cancel_child: Box<dyn FnOnce() + Send + Sync> = Box::new(move || child_token.cancel());
        let blocking_starter = parent.clone();
        let supervisor_instance = instance.clone();
        // Track `supervise_generations` on `parent` (not `child_owner`) while
        // transferring ownership of `child_owner` into the supervisor: dropping
        // `SinkProcessSink` cancels only `child_owner`, and `parent.stop().await`
        // waits until the supervisor kills any active child group, stops
        // `child_owner`, and finishes removing `work_dir`.
        parent.spawn(supervise_generations(
            child_owner,
            blocking_starter,
            supervisor_instance,
            restart_cfg,
            Some((first_process, first_piped)),
            peers_rx,
            pid_tx,
        ));

        // Launched directly via `PluginProcess::start_command` without OS
        // `plugin-shim` confinement; report honestly per ADR 0033.
        let confinement = PluginConfinement::Unconfined;
        let resolved = RunKindPlugin::Process {
            instance,
            confinement,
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
            digest,
            version,
            work_dir,
            confinement,
            pid: pid_rx,
            cancel_child: Some(cancel_child),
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

    /// Private `0o700` working directory created for this Sink process.
    #[must_use]
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Reported OS confinement level of this Sink process (ADR 0033).
    #[must_use]
    pub const fn confinement(&self) -> PluginConfinement {
        self.confinement
    }

    /// OS process ID of the active Sink process generation, or `None` between
    /// restarts or after shutdown.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        *self.pid.borrow()
    }

    /// Returns a sensible default write timeout ([`DEFAULT_WRITE_TIMEOUT`]).
    #[must_use]
    pub const fn default_write_timeout() -> Duration {
        DEFAULT_WRITE_TIMEOUT
    }
}

struct SinkProcessRestartConfig {
    name: String,
    binary: CachedSinkProcess,
    destination: SecretString,
    target: String,
    database: Option<String>,
    work_dir: PathBuf,
    masks: Masks,
    clock: Clock,
}

enum GenerationStop {
    Ended,
    NextPeer(InMemoryPeer),
    Shutdown,
}

fn restart_refused_error(binary: &str, err: &SinkProcessError) -> CallError {
    let (pinned, found) = match err {
        SinkProcessError::DigestMismatch {
            expected, actual, ..
        } => (Some(expected.to_string()), Some(actual.to_string())),
        _ => (None, None),
    };
    CallError::new(
        &PLUGIN_NOT_ALLOWED,
        format!("Sink process `{binary}` refused on restart: {err}"),
        &PluginNotAllowedDetails {
            plugin: binary.to_owned(),
            reason: NotAllowedReason::Digest,
            pinned,
            found,
            fix: format!(
                "reinstall `{binary}` matching the expected SHA-256 digest before retrying"
            ),
        },
    )
}

enum ReplacementSpawn {
    Started(Box<(PluginProcess, PipedProcess)>),
    RetryNextPeer,
    StopSupervisor,
}

async fn finish_replacement_spawn(
    verified: Result<File, SinkProcessError>,
    instance: &PluginInstance,
    config: &SinkProcessRestartConfig,
    pid_tx: &watch::Sender<Option<u32>>,
) -> ReplacementSpawn {
    let verified_file = match verified {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(
                sink = %config.name,
                binary = config.binary.spec().binary_name(),
                %err,
                "refusing sink process restart after verification failure"
            );
            let _ = pid_tx.send(None);
            // Stop the instance with `PLUGIN_NOT_ALLOWED` BEFORE caller drops
            // `peer` so `PluginInstance` exits immediately with a permanent
            // refusal rather than treating peer EOF as a transient crash.
            instance
                .stop_with(restart_refused_error(
                    config.binary.spec().binary_name(),
                    &err,
                ))
                .await;
            return ReplacementSpawn::StopSupervisor;
        }
    };

    // Spawn replacements on the async worker thread so Linux
    // `PR_SET_PDEATHSIG` stays bound to a long-lived worker thread.
    let command = build_sink_process_command(config, &verified_file);
    let started = PluginProcess::start_command(
        command,
        config.work_dir.clone(),
        config.binary.path().to_path_buf(),
    );
    drop(verified_file);
    match started {
        Ok(pair) => ReplacementSpawn::Started(Box::new(pair)),
        Err(source) => {
            tracing::warn!(
                sink = %config.name,
                binary = config.binary.spec().binary_name(),
                %source,
                "failed to spawn replacement sink process generation"
            );
            let _ = pid_tx.send(None);
            ReplacementSpawn::RetryNextPeer
        }
    }
}

async fn supervise_generations(
    child_owner: TaskOwner,
    blocking_starter: TaskStarter,
    instance: PluginInstance,
    config: SinkProcessRestartConfig,
    mut initial: Option<(PluginProcess, PipedProcess)>,
    mut peers_rx: mpsc::Receiver<InMemoryPeer>,
    pid_tx: watch::Sender<Option<u32>>,
) {
    let io_starter = (*child_owner).clone();
    let shutdown = child_owner.child_token();
    let mut pending_peer: Option<InMemoryPeer> = None;

    loop {
        let peer = if let Some(peer) = pending_peer.take() {
            peer
        } else {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                maybe_peer = peers_rx.recv() => {
                    let Some(peer) = maybe_peer else {
                        break;
                    };
                    peer
                }
            }
        };

        let (process, piped) = if let Some(first) = initial.take() {
            first
        } else {
            // Re-verify SHA-256 via `O_NOFOLLOW` on `child_owner`'s blocking
            // pool before spawning every replacement generation so tampered
            // binaries are refused immediately and `child_owner.stop().await`
            // waits for any cancelled verify thread to release its file handle.
            let binary_for_verify = config.binary.clone();
            let verified = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                res = child_owner.blocking(move || binary_for_verify.verify_and_open()) => res,
            };
            match finish_replacement_spawn(verified, &instance, &config, &pid_tx).await {
                ReplacementSpawn::Started(pair) => *pair,
                ReplacementSpawn::RetryNextPeer => continue,
                ReplacementSpawn::StopSupervisor => break,
            }
        };

        let _ = pid_tx.send(process.pid());
        match drive_generation(
            &io_starter,
            &config.name,
            &config.masks,
            process,
            piped,
            peer,
            &mut peers_rx,
        )
        .await
        {
            GenerationStop::Ended => {
                let _ = pid_tx.send(None);
            }
            GenerationStop::NextPeer(next) => {
                let _ = pid_tx.send(None);
                pending_peer = Some(next);
            }
            GenerationStop::Shutdown => {
                let _ = pid_tx.send(None);
                break;
            }
        }
    }

    // If shutdown arrived before peer 1 was consumed, ensure the pre-spawned
    // child group is killed cleanly.
    if let Some((process, _)) = initial.take() {
        process.kill_group().await;
    }
    let _ = pid_tx.send(None);

    // Drop peer/instance handles before stopping `child_owner` so a blocked
    // `peers_tx.send` inside `PluginInstance` unblocks immediately and every
    // child task (`PluginInstance`, `PluginFetch`, or a cancelled verify read)
    // finishes draining before `work_dir` is removed.
    drop(pending_peer);
    drop(peers_rx);
    drop(instance);
    child_owner.stop().await;

    // Clean up private `work_dir` only on final shutdown (preserved across restarts).
    remove_work_dir(
        &blocking_starter,
        config.clock,
        &config.name,
        config.work_dir,
    )
    .await;
}

async fn remove_work_dir(
    blocking_starter: &TaskStarter,
    clock: Clock,
    sink_name: &str,
    work_dir: PathBuf,
) {
    let mut attempt = 0usize;
    loop {
        let dir = work_dir.clone();
        let outcome = blocking_starter
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "removing private sink process work_dir runs on blocking threads"
                )]
                fs::remove_dir_all(&dir)
            })
            .await;

        match outcome {
            Ok(()) => return,
            Err(err) => match cleanup::classify_remove_error(attempt, &err) {
                CleanupDecision::Done => return,
                CleanupDecision::RetryAfter(delay) => {
                    attempt += 1;
                    clock.sleep(delay).await;
                }
                CleanupDecision::GiveUp => {
                    tracing::warn!(
                        sink = %sink_name,
                        work_dir = %work_dir.display(),
                        %err,
                        "failed to remove private sink process work_dir during shutdown"
                    );
                    return;
                }
            },
        }
    }
}

async fn drive_generation(
    io_starter: &TaskStarter,
    sink_name: &str,
    masks: &Masks,
    mut process: PluginProcess,
    piped: PipedProcess,
    peer: InMemoryPeer,
    peers_rx: &mut mpsc::Receiver<InMemoryPeer>,
) -> GenerationStop {
    let shutdown = io_starter.child_token();
    let gen_owner = io_starter.child();
    let gen_token = gen_owner.token().clone();

    let (stdin_tx, mut stdin_rx) = oneshot::channel::<()>();
    let (stdout_tx, mut stdout_rx) = oneshot::channel::<()>();

    let mut from_engine = peer.from_engine;
    let mut to_engine = peer.to_engine;
    let mut child_stdin = piped.stdin;
    let mut child_stdout = piped.stdout;
    let child_stderr = piped.stderr;

    let stdin_cancel = gen_token.clone();
    gen_owner.spawn(async move {
        tokio::select! {
            biased;
            () = stdin_cancel.cancelled() => {}
            _ = tokio::io::copy(&mut from_engine, &mut child_stdin) => {}
        }
        drop(child_stdin);
        let _ = stdin_tx.send(());
    });

    let stdout_cancel = gen_token.clone();
    gen_owner.spawn(async move {
        tokio::select! {
            biased;
            () = stdout_cancel.cancelled() => {}
            _ = tokio::io::copy(&mut child_stdout, &mut to_engine) => {}
        }
        drop(to_engine);
        let _ = stdout_tx.send(());
    });

    let stderr_cancel = gen_token.clone();
    let stderr_sink = sink_name.to_owned();
    let stderr_masks = masks.clone();
    gen_owner.spawn(async move {
        tokio::select! {
            biased;
            () = stderr_cancel.cancelled() => {}
            () = drain_bounded_stderr(child_stderr, &stderr_sink, &stderr_masks) => {}
        }
    });

    let outcome = tokio::select! {
        biased;
        () = shutdown.cancelled() => {
            process.kill_group().await;
            GenerationStop::Shutdown
        }
        _ = &mut stdin_rx => {
            // `from_engine` hit EOF (generation ended by `PluginInstance`) or
            // child closed stdin: kill any hung child immediately.
            process.kill_group().await;
            GenerationStop::Ended
        }
        _ = &mut stdout_rx => {
            process.kill_group().await;
            GenerationStop::Ended
        }
        _ = process.ended() => {
            // Child exited on its own: reap/kill any remaining group members,
            // then let `stdout_rx` drain buffered output and close `to_engine`
            // so `PluginInstance` observes EOF cleanly.
            process.kill_group().await;
            tokio::select! {
                biased;
                () = shutdown.cancelled() => GenerationStop::Shutdown,
                _ = &mut stdout_rx => GenerationStop::Ended,
            }
        }
        maybe_next = peers_rx.recv() => {
            // Fallback if `PluginInstance` already moved to the next generation
            // while `child_stdin` was blocked on a full pipe.
            process.kill_group().await;
            match maybe_next {
                Some(next) => GenerationStop::NextPeer(next),
                None => GenerationStop::Shutdown,
            }
        }
    };

    gen_owner.stop().await;
    outcome
}

#[derive(Debug, PartialEq, Eq)]
struct BoundedStderrLine {
    text: String,
    truncated: bool,
}

/// Bounded `\n`-delimited reader for child stderr lines that caps retained
/// memory at `max_bytes` while draining any overflow bytes through `\n`.
struct BoundedStderrReader {
    buf: Vec<u8>,
    truncated: bool,
    max_bytes: usize,
}

impl BoundedStderrReader {
    const fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            truncated: false,
            max_bytes,
        }
    }

    async fn next_line<R: AsyncBufRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<Option<BoundedStderrLine>> {
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                if self.buf.is_empty() && !self.truncated {
                    return Ok(None);
                }
                return Ok(Some(self.finish_line()));
            }

            let newline_pos = chunk.iter().position(|&b| b == b'\n');
            let data = &chunk[..newline_pos.unwrap_or(chunk.len())];
            if !self.truncated {
                let remaining = self.max_bytes.saturating_sub(self.buf.len());
                if data.len() <= remaining {
                    self.buf.extend_from_slice(data);
                } else {
                    self.buf.extend_from_slice(&data[..remaining]);
                    self.truncated = true;
                }
            }

            let consumed = newline_pos.map_or(chunk.len(), |pos| pos + 1);
            reader.consume(consumed);

            if newline_pos.is_some() {
                return Ok(Some(self.finish_line()));
            }
        }
    }

    fn finish_line(&mut self) -> BoundedStderrLine {
        if !self.truncated && self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        let truncated = self.truncated;
        self.buf.clear();
        self.truncated = false;
        BoundedStderrLine { text, truncated }
    }
}

async fn drain_bounded_stderr<R: tokio::io::AsyncRead + Unpin>(
    stderr: R,
    sink_name: &str,
    masks: &Masks,
) {
    let mut reader = BufReader::new(stderr);
    let mut lines = BoundedStderrReader::new(MAX_STDERR_LINE_BYTES);
    while let Ok(Some(line)) = lines.next_line(&mut reader).await {
        let masked = masks.apply(&line.text, MaskScope::Kept);
        if line.truncated {
            tracing::debug!(
                sink = %sink_name,
                truncated = true,
                max_bytes = MAX_STDERR_LINE_BYTES,
                stderr = %masked,
                "sink process diagnostic (truncated)"
            );
        } else {
            tracing::debug!(sink = %sink_name, stderr = %masked, "sink process diagnostic");
        }
    }
}

fn build_sink_process_command(config: &SinkProcessRestartConfig, verified_file: &File) -> Command {
    #[cfg(target_os = "linux")]
    let mut command = {
        use std::os::fd::AsRawFd as _;
        // Execute the already-verified `O_NOFOLLOW` descriptor directly via
        // `/proc/self/fd/<n>`, closing the verify-to-exec TOCTOU window.
        let mut cmd = Command::new(format!("/proc/self/fd/{}", verified_file.as_raw_fd()));
        cmd.arg0(config.binary.path());
        cmd
    };
    #[cfg(not(target_os = "linux"))]
    let mut command = {
        let _ = verified_file;
        Command::new(config.binary.path())
    };
    command.current_dir(&config.work_dir);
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
    command
}

impl Primitives for SinkProcessSink {
    type Error = PluginSinkError;

    fn published_records(&self) -> Option<u64> {
        self.inner.published_records()
    }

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
        "name": spec.binary_name(),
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
    reason = "unit tests create temporary cache directories, symlinks, and tamper with cached bytes"
)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::Duration;

    use goodfetch_engine::CallError;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::DEADLINE_EXCEEDED;
    use goodfetch_protocol::foxhound::sink::{
        SINK_HANDLER_FAILED, SINK_UNAVAILABLE, SinkType, WriteMode,
    };
    use goodfetch_protocol::plugin::approvals::PLUGIN_NOT_ALLOWED;
    #[cfg(target_os = "linux")]
    use goodfetch_protocol::run::PluginConfinement;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_protocol::usage::LIMIT_REACHED;
    use rstest::rstest;
    use secrecy::SecretString;
    use serde_json::json;

    use super::{
        CachedSinkProcess, ENGINE_VERSION, Sha256Digest, SinkProcessCache, SinkProcessError,
        SinkProcessLaunch, SinkProcessSink, first_party_sink_process, map_sink_process_failure,
    };
    use crate::contract::FailureKind;
    use crate::plugin_sink::PluginSinkError;

    fn test_launch(name: &str, binary: CachedSinkProcess) -> SinkProcessLaunch {
        SinkProcessLaunch {
            name: name.to_owned(),
            binary,
            destination: SecretString::from("mongodb://127.0.0.1:27017/db".to_owned()),
            target: "records".to_owned(),
            database: None,
            mode: WriteMode::Append,
            key: None,
            clock: Clock::system(),
            write_timeout: Duration::from_secs(5),
            layer: SettingsLayer::Run,
            masks: Masks::new(),
            accounts: None,
            lease: None,
        }
    }

    #[rstest]
    #[case::deps(Some("custom"), Some("build/deps/engine"), &["custom", "build/deps", "build"])]
    #[case::blank_override(Some("   "), Some("bin/engine"), &["bin"])]
    #[case::missing_executable(Some("custom"), None, &["custom"])]
    #[case::no_override(None, Some("bin/engine"), &["bin"])]
    fn sink_binary_search_prefers_an_explicit_directory(
        #[case] directory: Option<&str>,
        #[case] executable: Option<&str>,
        #[case] expected: &[&str],
    ) {
        let paths =
            super::default_search_dirs_with(directory, executable.map(std::path::Path::new));
        assert_eq!(
            paths,
            expected.iter().map(PathBuf::from).collect::<Vec<_>>()
        );
    }

    #[test]
    fn mongodb_is_registered_as_first_party_sink_process() {
        let spec = first_party_sink_process(SinkType::Mongodb).expect("mongodb spec");
        assert_eq!(spec.binary_name(), "goodfetch-plugin-sink-mongodb");
        assert_eq!(spec.default_target(), "records");
        assert_eq!(spec.sink_type(), SinkType::Mongodb);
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
        assert_eq!(installed.version(), ENGINE_VERSION);
        assert_eq!(installed.digest(), &expected);
        let resolved = cache
            .resolve_verified(spec, ENGINE_VERSION, &expected)
            .unwrap();
        assert_eq!(resolved.path(), installed.path());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let bin_mode = std::fs::symlink_metadata(installed.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(bin_mode, 0o700, "cached binary must be 0700");
            let dir_mode = std::fs::symlink_metadata(installed.path().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "cached dir must be 0700");
            let digest_file = temp
                .path()
                .join(spec.binary_name())
                .join(ENGINE_VERSION)
                .join("current.digest");
            let digest_mode = std::fs::symlink_metadata(&digest_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(digest_mode, 0o600, "current.digest must be 0600");
        }

        // Tampering with the cached file on disk causes DigestMismatch on resolve and verify.
        std::fs::write(installed.path(), b"tampered-binary").unwrap();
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

    #[test]
    fn cache_rejects_parent_dir_traversal() {
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let payload = b"binary-bytes";
        let digest = Sha256Digest::of_bytes(payload);
        let bad_cache = SinkProcessCache::new(PathBuf::from("/tmp/goodfetch/../escape"));
        let err = bad_cache
            .install_bytes(spec, ENGINE_VERSION, &digest, payload)
            .unwrap_err();
        assert!(matches!(err, SinkProcessError::Io { .. }));
        assert!(Sha256Digest::of_file(std::path::Path::new("a/../b")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cache_rejects_symlinks_in_binary_ancestors_digest_and_search_dirs() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let payload = b"real-sink-bytes";
        let digest = Sha256Digest::of_bytes(payload);

        // 1. Symlinked cached binary is rejected on resolve_verified and verify().
        let cache1 = SinkProcessCache::new(temp.path().join("c1"));
        let installed = cache1
            .install_bytes(spec, ENGINE_VERSION, &digest, payload)
            .unwrap();
        let external_file = outside.path().join("external-bin");
        std::fs::write(&external_file, payload).unwrap();
        std::fs::remove_file(installed.path()).unwrap();
        symlink(&external_file, installed.path()).unwrap();
        assert!(matches!(
            cache1.resolve_verified(spec, ENGINE_VERSION, &digest),
            Err(SinkProcessError::Io { .. })
        ));
        assert!(matches!(
            installed.verify(),
            Err(SinkProcessError::Io { .. })
        ));
        assert!(matches!(
            Sha256Digest::of_file(installed.path()),
            Err(SinkProcessError::Io { .. })
        ));

        // 2. Symlinked cache ancestor directory is rejected.
        let cache2_root = temp.path().join("c2");
        std::fs::create_dir_all(&cache2_root).unwrap();
        symlink(outside.path(), cache2_root.join(spec.binary_name())).unwrap();
        let cache2 = SinkProcessCache::new(&cache2_root);
        assert!(matches!(
            cache2.install_bytes(spec, ENGINE_VERSION, &digest, payload),
            Err(SinkProcessError::Io { .. })
        ));

        // 3. Symlinked search_dirs candidate is rejected.
        let search_dir = temp.path().join("search");
        std::fs::create_dir_all(&search_dir).unwrap();
        symlink(&external_file, search_dir.join(spec.executable_filename())).unwrap();
        let cache3 = SinkProcessCache::new(temp.path().join("c3"));
        assert!(matches!(
            cache3.resolve_from_search_paths(spec, None, &[search_dir]),
            Err(SinkProcessError::Io { .. })
        ));

        // 4. Symlinked current.digest is rejected.
        let cache4 = SinkProcessCache::new(temp.path().join("c4"));
        let _ = cache4
            .install_bytes(spec, ENGINE_VERSION, &digest, payload)
            .unwrap();
        let record_path = temp
            .path()
            .join("c4")
            .join(spec.binary_name())
            .join(ENGINE_VERSION)
            .join("current.digest");
        let external_digest = outside.path().join("external.digest");
        std::fs::write(&external_digest, format!("{digest}\n")).unwrap();
        std::fs::remove_file(&record_path).unwrap();
        symlink(&external_digest, &record_path).unwrap();
        assert!(matches!(
            cache4.resolve_from_search_paths(spec, None, &[]),
            Err(SinkProcessError::Io { .. })
        ));
    }

    #[test]
    fn unpinned_resolve_checks_current_digest_first_and_never_overwrites_tampered_cache() {
        let temp = tempfile::tempdir().unwrap();
        let cache = SinkProcessCache::new(temp.path().join("cache"));
        let search_dir = temp.path().join("search");
        std::fs::create_dir_all(&search_dir).unwrap();

        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let v1_bytes = b"sink-binary-v1";
        let v2_bytes = b"sink-binary-v2-attacker";
        let candidate = search_dir.join(spec.executable_filename());
        std::fs::write(&candidate, v1_bytes).unwrap();

        // First unpinned resolve caches v1 and writes current.digest.
        let first = cache
            .resolve_from_search_paths(spec, None, std::slice::from_ref(&search_dir))
            .unwrap();
        assert_eq!(first.digest(), &Sha256Digest::of_bytes(v1_bytes));

        // Even if search_dirs later changes to v2, unpinned resolve trusts cached current.digest first.
        std::fs::write(&candidate, v2_bytes).unwrap();
        let second = cache
            .resolve_from_search_paths(spec, None, std::slice::from_ref(&search_dir))
            .unwrap();
        assert_eq!(second.digest(), first.digest());

        // Tampering with the cached binary must return DigestMismatch and NEVER overwrite from search_dirs.
        std::fs::write(first.path(), b"corrupted").unwrap();
        let err = cache
            .resolve_from_search_paths(spec, None, std::slice::from_ref(&search_dir))
            .unwrap_err();
        assert!(matches!(err, SinkProcessError::DigestMismatch { .. }));

        // Tampering with current.digest text must return InvalidDigest and NEVER overwrite it.
        let record_path = temp
            .path()
            .join("cache")
            .join(spec.binary_name())
            .join(ENGINE_VERSION)
            .join("current.digest");
        std::fs::write(&record_path, "not-a-valid-digest\n").unwrap();
        let bad_record = cache
            .resolve_from_search_paths(spec, None, std::slice::from_ref(&search_dir))
            .unwrap_err();
        assert!(matches!(bad_record, SinkProcessError::InvalidDigest(_)));
    }

    #[test]
    fn concurrent_install_bytes_uses_unique_atomic_temp_files() {
        let temp = tempfile::tempdir().unwrap();
        let cache = SinkProcessCache::new(temp.path());
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let payload = b"concurrent-install-payload";
        let digest = Sha256Digest::of_bytes(payload);

        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let cache = cache.clone();
                    let digest = digest.clone();
                    scope.spawn(move || {
                        let cached = cache
                            .install_bytes(spec, ENGINE_VERSION, &digest, payload)
                            .unwrap();
                        cached.verify().unwrap();
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        });
    }

    #[rstest]
    #[case::verbatim_drive(r"\\?\D:\$Extend\$Deleted\001800000004456E4537619B", true)]
    #[case::verbatim_lowercase(r"\\?\d:\$extend\$deleted\001800000004456e4537619b", true)]
    #[case::verbatim_uppercase(r"\\?\D:\$EXTEND\$DELETED\001800000004456E4537619B", true)]
    #[case::verbatim_mixed_case(r"\\?\C:\$extend\$Deleted\0001000000000001", true)]
    #[case::drive_letter(r"D:\$Extend\$Deleted\001800000004456E4537619B", true)]
    #[case::forward_slash_drive("D:/$Extend/$Deleted/001800000004456E4537619B", true)]
    #[case::volume_guid(
        r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\$Extend\$Deleted\001800000004456E4537619B",
        true
    )]
    #[case::device_namespace(r"\\.\D:\$Extend\$Deleted\001800000004456E4537619B", true)]
    #[case::escaped_system32(r"\\?\C:\Windows\System32\cmd.exe", false)]
    #[case::sibling_temp_dir(r"\\?\D:\gf-temp\.tmpOther\goodfetch-plugin-sink-mongodb.exe", false)]
    #[case::extend_without_deleted(r"\\?\D:\$Extend\001800000004456E4537619B", false)]
    #[case::extend_other_subdir(r"\\?\D:\$Extend\$Reparse\001800000004456E4537619B", false)]
    #[case::deleted_without_extend(r"\\?\D:\$Deleted\001800000004456E4537619B", false)]
    #[case::deleted_dir_only(r"\\?\D:\$Extend\$Deleted", false)]
    #[case::deleted_dir_trailing_sep(r"\\?\D:\$Extend\$Deleted\", false)]
    #[case::extend_lookalike(r"\\?\D:\$ExtendCopy\$Deleted\001800000004456E4537619B", false)]
    #[case::deleted_lookalike(r"\\?\D:\$Extend\$DeletedCopy\001800000004456E4537619B", false)]
    #[case::relative_path(r"$Extend\$Deleted\001800000004456E4537619B", false)]
    #[case::unc_hostname_lookalike(r"\\$Extend\$Deleted\001800000004456E4537619B", false)]
    #[case::unix_path("/tmp/$Extend/$Deleted/001800000004456E4537619B", false)]
    fn windows_ntfs_deleted_path_matches_only_deleted_entries(
        #[case] raw_path: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(
            super::is_windows_ntfs_deleted_path(std::path::Path::new(raw_path)),
            expected,
            "path `{raw_path}`"
        );
    }

    #[test]
    fn windows_rename_idempotency_checks_regular_bytes_and_refuses_non_regular_targets() {
        use super::{
            is_windows_transient_rename_error, is_windows_transient_verify_error,
            target_matches_regular_bytes,
        };

        assert!(is_windows_transient_rename_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(is_windows_transient_rename_error(
            &std::io::Error::from_raw_os_error(5)
        ));
        assert!(is_windows_transient_rename_error(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(!is_windows_transient_rename_error(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        assert!(!is_windows_transient_rename_error(&std::io::Error::from(
            std::io::ErrorKind::InvalidInput
        )));

        assert!(is_windows_transient_verify_error(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        assert!(is_windows_transient_verify_error(
            &std::io::Error::from_raw_os_error(2)
        ));
        assert!(is_windows_transient_verify_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(is_windows_transient_verify_error(
            &std::io::Error::from_raw_os_error(5)
        ));
        assert!(is_windows_transient_verify_error(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(!is_windows_transient_verify_error(&std::io::Error::from(
            std::io::ErrorKind::InvalidInput
        )));
        assert!(!is_windows_transient_verify_error(&std::io::Error::from(
            std::io::ErrorKind::AlreadyExists
        )));

        let temp = tempfile::tempdir().unwrap();
        let payload = b"verified-sink-bytes";
        let missing = temp.path().join("missing");
        assert!(!target_matches_regular_bytes(&missing, payload).unwrap());

        let matching = temp.path().join("matching");
        std::fs::write(&matching, payload).unwrap();
        assert!(target_matches_regular_bytes(&matching, payload).unwrap());

        let tampered_same_len = temp.path().join("tampered-same-len");
        std::fs::write(&tampered_same_len, b"TAMPERED-sink-bytes").unwrap();
        assert!(!target_matches_regular_bytes(&tampered_same_len, payload).unwrap());

        let tampered_diff_len = temp.path().join("tampered-diff-len");
        std::fs::write(&tampered_diff_len, b"short").unwrap();
        assert!(!target_matches_regular_bytes(&tampered_diff_len, payload).unwrap());

        let tampered_longer = temp.path().join("tampered-longer");
        std::fs::write(&tampered_longer, b"verified-sink-bytes-extra-trailing").unwrap();
        assert!(!target_matches_regular_bytes(&tampered_longer, payload).unwrap());

        let empty_file = temp.path().join("empty");
        std::fs::write(&empty_file, b"").unwrap();
        assert!(target_matches_regular_bytes(&empty_file, b"").unwrap());
        assert!(!target_matches_regular_bytes(&matching, b"").unwrap());

        let dir_target = temp.path().join("dir-target");
        std::fs::create_dir(&dir_target).unwrap();
        assert!(matches!(
            target_matches_regular_bytes(&dir_target, payload),
            Err(SinkProcessError::Io { .. })
        ));

        #[cfg(unix)]
        {
            let link_target = temp.path().join("link-target");
            std::os::unix::fs::symlink(&matching, &link_target).unwrap();
            assert!(matches!(
                target_matches_regular_bytes(&link_target, payload),
                Err(SinkProcessError::Io { .. })
            ));
        }
    }

    #[test]
    fn start_async_verifies_off_worker_and_reports_unconfined_with_private_work_dir() {
        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let cache = SinkProcessCache::new(temp.path());
            let spec = first_party_sink_process(SinkType::Mongodb).unwrap();

            // Use a real ELF executable (current test binary) just to prove
            // `start_async` verifies off-worker, creates a private 0o700
            // `work_dir` outside the binary digest dir, executes via
            // `/proc/self/fd/<n>` on Linux, and reports `Unconfined`.
            let payload = b"tamper-check-payload";
            let digest = Sha256Digest::of_bytes(payload);
            let cached = cache
                .install_bytes(spec, ENGINE_VERSION, &digest, payload)
                .unwrap();
            std::fs::write(cached.path(), b"tampered-before-start-async").unwrap();

            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let err = SinkProcessSink::start_async(&owner, test_launch("mongo_async", cached))
                .await
                .unwrap_err();
            assert!(matches!(err, SinkProcessError::DigestMismatch { .. }));

            // Launch a verified real ELF (`/bin/true` or `/usr/bin/true` if present)
            // to check `work_dir` permissions and `PluginConfinement::Unconfined`.
            #[cfg(target_os = "linux")]
            let launched_work_dir =
                if let Some(elf_path) = find_system_bin(&["/usr/bin/true", "/bin/true"]) {
                    let elf_digest = Sha256Digest::of_file(&elf_path).unwrap();
                    let elf_cached = cache
                        .install_from_path(spec, ENGINE_VERSION, Some(&elf_digest), &elf_path)
                        .unwrap();
                    let sink = SinkProcessSink::start_async(
                        &owner,
                        test_launch("mongo_elf", elf_cached.clone()),
                    )
                    .await
                    .unwrap();
                    assert_eq!(sink.confinement(), PluginConfinement::Unconfined);
                    let work_dir = sink.work_dir().to_path_buf();
                    assert_ne!(
                        work_dir.as_path(),
                        elf_cached.path().parent().unwrap(),
                        "work_dir must not be the binary cache directory"
                    );
                    if let Ok(meta) = std::fs::symlink_metadata(&work_dir) {
                        use std::os::unix::fs::PermissionsExt as _;
                        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
                    }
                    drop(sink);
                    Some(work_dir)
                } else {
                    None
                };

            owner.stop().await;
            #[cfg(target_os = "linux")]
            if let Some(work_dir) = launched_work_dir {
                assert!(
                    !work_dir.exists(),
                    "work_dir `{}` must be removed before owner.stop() returns",
                    work_dir.display()
                );
            }
        });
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

    #[test]
    fn bounded_stderr_reader_caps_huge_lines_drains_overflow_and_continues() {
        use tokio::io::{AsyncWriteExt as _, BufReader};

        use super::{BoundedStderrLine, BoundedStderrReader};

        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Small duplex pipe (256 B) proves draining a 128 KiB line never
            // deadlocks the child writer and never allocates unboundedly.
            let (mut writer, reader) = tokio::io::duplex(256);
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            owner.spawn(async move {
                let chunk = vec![b'x'; 4096];
                for _ in 0..32 {
                    writer.write_all(&chunk).await.unwrap();
                }
                writer.write_all(b"\nafter-overflow\r\n").await.unwrap();
                // Multi-byte UTF-8 character straddling the 64-byte cap.
                let mut utf8_edge = vec![b'a'; 62];
                utf8_edge.extend_from_slice("🦀tail".as_bytes());
                utf8_edge.push(b'\n');
                writer.write_all(&utf8_edge).await.unwrap();
                writer.write_all(b"no-trailing-newline").await.unwrap();
                writer.shutdown().await.unwrap();
            });

            let mut buffered = BufReader::new(reader);
            let mut lines = BoundedStderrReader::new(64);

            let huge = lines.next_line(&mut buffered).await.unwrap().unwrap();
            assert!(huge.truncated, "128 KiB line must be marked truncated");
            assert_eq!(huge.text.len(), 64, "retained bytes must be capped at 64");
            assert!(huge.text.bytes().all(|b| b == b'x'));

            let after = lines.next_line(&mut buffered).await.unwrap().unwrap();
            assert_eq!(
                after,
                BoundedStderrLine {
                    text: "after-overflow".to_owned(),
                    truncated: false,
                }
            );

            let utf8_split = lines.next_line(&mut buffered).await.unwrap().unwrap();
            assert!(utf8_split.truncated);
            assert!(utf8_split.text.starts_with(&"a".repeat(62)));

            let tail = lines.next_line(&mut buffered).await.unwrap().unwrap();
            assert_eq!(
                tail,
                BoundedStderrLine {
                    text: "no-trailing-newline".to_owned(),
                    truncated: false,
                }
            );

            assert!(lines.next_line(&mut buffered).await.unwrap().is_none());
            owner.stop().await;
        });
    }

    #[cfg(target_os = "linux")]
    fn find_system_bin(candidates: &[&str]) -> Option<PathBuf> {
        candidates
            .iter()
            .copied()
            .filter_map(|p| std::fs::canonicalize(p).ok())
            .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restarting_sink_process_preserves_work_dir_and_refuses_tampered_binary_on_restart() {
        use crate::contract::RunCopy;

        let Some(elf_path) = find_system_bin(&["/usr/bin/true", "/bin/true"]) else {
            return;
        };

        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let cache = SinkProcessCache::new(temp.path());
            let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
            let elf_digest = Sha256Digest::of_file(&elf_path).unwrap();
            let cached = cache
                .install_from_path(spec, ENGINE_VERSION, Some(&elf_digest), &elf_path)
                .unwrap();

            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let sink = SinkProcessSink::start_async(
                &owner,
                SinkProcessLaunch {
                    write_timeout: Duration::from_secs(10),
                    ..test_launch("mongo_tamper_restart", cached.clone())
                },
            )
            .await
            .unwrap();
            let work_dir = sink.work_dir().to_path_buf();

            // Wait for generation 1 (`/usr/bin/true`) to exit so the supervisor
            // finishes gen 1 and `PluginInstance` enters its 1s restart backoff.
            let mut pid_watch = sink.pid.clone();
            let _ =
                tokio::time::timeout(Duration::from_secs(5), pid_watch.wait_for(Option::is_none))
                    .await
                    .expect("gen 1 should exit promptly");
            assert!(
                work_dir.exists(),
                "work_dir must be preserved across restart generations"
            );

            // Tamper with the cached binary on disk BEFORE generation 2 spawns.
            std::fs::write(cached.path(), b"tampered-between-generations").unwrap();

            // Calling probe queues through backoff; gen 2 re-verifies SHA-256 on
            // `child_owner.blocking`, detects tampering, and stops the instance with
            // `PLUGIN_NOT_ALLOWED` (Permanent).
            let err = sink
                .inner
                .probe_async(&RunCopy {
                    run_id: "r-tamper".into(),
                    run_epoch: 1,
                })
                .await
                .unwrap_err();
            let call_err = err.call_error().expect("expected CallError on tamper");
            assert_eq!(
                call_err.code(),
                PLUGIN_NOT_ALLOWED.name,
                "tampered restart must fail closed with PLUGIN_NOT_ALLOWED, got: {call_err}"
            );
            assert_eq!(
                map_sink_process_failure("mongo_tamper_restart", err).kind(),
                FailureKind::Permanent
            );

            drop(sink);
            owner.stop().await;
            assert!(
                !work_dir.exists(),
                "work_dir must be cleaned up once SinkProcessSink shuts down"
            );
        });
    }

    #[cfg(target_os = "linux")]
    fn install_cat_sink_process(dir: &Path) -> CachedSinkProcess {
        let cat_path =
            find_system_bin(&["/usr/bin/cat", "/bin/cat"]).expect("cat binary must exist on Linux");
        let cache = SinkProcessCache::new(dir);
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let cat_digest = Sha256Digest::of_file(&cat_path).unwrap();
        cache
            .install_from_path(spec, ENGINE_VERSION, Some(&cat_digest), &cat_path)
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_stop_waits_for_active_sink_process_teardown_after_handle_drop() {
        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let cached = install_cat_sink_process(temp.path());
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let sink =
                SinkProcessSink::start_async(&owner, test_launch("mongo_drop_then_stop", cached))
                    .await
                    .unwrap();
            let work_dir = sink.work_dir().to_path_buf();
            let child_pid = sink.pid().expect("running child pid");
            assert!(work_dir.exists(), "work_dir must exist while sink runs");

            drop(sink);
            assert!(
                !owner.is_cancelled(),
                "dropping SinkProcessSink must cancel only its child owner, not the parent"
            );
            owner.stop().await;

            assert!(
                !work_dir.exists(),
                "work_dir `{}` must be removed before owner.stop() returns",
                work_dir.display()
            );
            assert!(
                !PathBuf::from(format!("/proc/{child_pid}")).exists(),
                "child pid {child_pid} must be killed and reaped before owner.stop() returns"
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_stop_waits_for_active_sink_process_teardown_while_handle_held() {
        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let cached = install_cat_sink_process(temp.path());
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let sink =
                SinkProcessSink::start_async(&owner, test_launch("mongo_stop_while_held", cached))
                    .await
                    .unwrap();
            let work_dir = sink.work_dir().to_path_buf();
            let child_pid = sink.pid().expect("running child pid");

            owner.stop().await;

            assert!(
                !work_dir.exists(),
                "work_dir `{}` must be removed before owner.stop() returns even while handle is held",
                work_dir.display()
            );
            assert!(
                !PathBuf::from(format!("/proc/{child_pid}")).exists(),
                "child pid {child_pid} must be killed and reaped before owner.stop() returns"
            );
            drop(sink);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_stop_tolerates_already_removed_work_dir() {
        let (subscriber, captured) = goodfetch_test_support::capturing(&[(
            "goodfetch_sink::sink_process",
            tracing::Level::WARN,
        )]);
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                let temp = tempfile::tempdir().unwrap();
                let cached = install_cat_sink_process(temp.path());
                let owner = TaskOwner::root(BlockingPolicy::Threads);
                let sink = SinkProcessSink::start_async(
                    &owner,
                    test_launch("mongo_pre_removed_work_dir", cached),
                )
                .await
                .unwrap();
                let work_dir = sink.work_dir().to_path_buf();
                let child_pid = sink.pid().expect("running child pid");

                std::fs::remove_dir_all(&work_dir).unwrap();
                assert!(!work_dir.exists());

                drop(sink);
                owner.stop().await;

                assert!(!work_dir.exists());
                assert!(
                    !PathBuf::from(format!("/proc/{child_pid}")).exists(),
                    "child pid {child_pid} must be killed and reaped before owner.stop() returns"
                );
            });
        });
        let warnings = String::from_utf8_lossy(&captured.written()).into_owned();
        assert!(
            warnings.is_empty(),
            "already-removed work_dir must not log shutdown warnings, got: {warnings}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generation_kills_hung_child_immediately_when_from_engine_hits_eof() {
        use goodfetch_engine::plugin_host::instance::InMemoryPeer;
        use goodfetch_engine::plugin_host::process::PluginProcess;
        use tokio::process::Command;
        use tokio::sync::mpsc;

        use super::{GenerationStop, drive_generation};

        let Some(sleep_path) = find_system_bin(&["/usr/bin/sleep", "/bin/sleep"]) else {
            return;
        };

        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let owner = TaskOwner::root(BlockingPolicy::Threads);

            let mut cmd = Command::new(&sleep_path);
            cmd.arg("60");
            let (process, piped) =
                PluginProcess::start_command(cmd, temp.path().to_path_buf(), sleep_path.clone())
                    .unwrap();
            let child_pid = process.pid().expect("running child pid");
            let proc_dir = PathBuf::from(format!("/proc/{child_pid}"));
            assert!(proc_dir.exists(), "sleep child must start alive");

            let (engine_write, from_engine) = tokio::io::duplex(4096);
            let (to_engine, _engine_read) = tokio::io::duplex(4096);
            let peer = InMemoryPeer {
                from_engine,
                to_engine,
            };
            let (_peers_tx, mut peers_rx) = mpsc::channel::<InMemoryPeer>(1);
            let io_starter = (*owner).clone();

            // Simulate `PluginInstance` ending the generation by dropping `engine_write`
            // (EOF on `from_engine`): `sleep 60` ignores stdin EOF, so only an immediate
            // `process.kill_group().await` terminates it within the timeout.
            let drive = async {
                drive_generation(
                    &io_starter,
                    "hung_sink",
                    &Masks::new(),
                    process,
                    piped,
                    peer,
                    &mut peers_rx,
                )
                .await
            };

            let stop_reason = tokio::time::timeout(Duration::from_secs(5), async {
                let drop_stdin = async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    drop(engine_write);
                };
                let (stop, ()) = tokio::join!(drive, drop_stdin);
                stop
            })
            .await
            .expect("drive_generation must kill hung child immediately on from_engine EOF");

            assert!(matches!(stop_reason, GenerationStop::Ended));
            assert!(
                !proc_dir.exists(),
                "hung child pid {child_pid} must be killed and reaped when generation ends"
            );

            owner.stop().await;
        });
    }
}
