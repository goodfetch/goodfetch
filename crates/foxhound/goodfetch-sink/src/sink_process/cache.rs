//! Content-addressed SHA-256 binary digest cache and search-path resolver for
//! first-party Sink processes (ADRs 0026, 0033 and 0067).

use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

mod fs_ops;

pub(super) use self::fs_ops::create_private_work_dir;
use self::fs_ops::{
    create_private_cache_dirs, find_search_candidate, invalid_path_error, open_regular_nofollow,
    validate_no_parent_dir, verify_contained_file, verify_existing_cache_ancestors,
    write_atomic_file,
};
#[cfg(any(windows, test))]
pub(super) use self::fs_ops::{
    is_windows_ntfs_deleted_path, is_windows_transient_rename_error,
    is_windows_transient_verify_error, target_matches_regular_bytes,
};
use super::{ENGINE_VERSION, ENV_PROCESS_DIR, SinkProcessError, SinkProcessSpec};

/// Streaming buffer size used when hashing Sink process executables.
const HASH_CHUNK_BYTES: usize = 16 * 1024;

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
    pub(super) fn verify_and_open(&self) -> Result<File, SinkProcessError> {
        ensure_engine_version(self.spec.binary_name(), &self.version)?;
        verify_contained_file(&self.cache_root, &self.path)?;
        let context = format!("verifying cached sink binary `{}`", self.path.display());
        let mut file = open_regular_nofollow(&self.path, &context)?;
        let actual = Sha256Digest::of_reader(&mut file, &context)?;
        if actual != self.digest {
            return Err(SinkProcessError::DigestMismatch {
                binary: self.spec.binary_name().to_owned(),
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
            .join(spec.binary_name())
            .join(version)
            .join(digest.hex())
            .join(spec.executable_filename())
    }

    fn current_digest_path(&self, spec: SinkProcessSpec, version: &str) -> PathBuf {
        self.root
            .join(spec.binary_name())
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
        ensure_engine_version(spec.binary_name(), version)?;
        let actual = Sha256Digest::of_bytes(bytes);
        if actual != *expected {
            return Err(SinkProcessError::DigestMismatch {
                binary: spec.binary_name().to_owned(),
                expected: expected.clone(),
                actual,
            });
        }
        let parent =
            create_private_cache_dirs(&self.root, &[spec.binary_name(), version, expected.hex()])?;
        let filename = spec.executable_filename();
        let dest = parent.join(&filename);
        write_atomic_file(&parent, &dest, &filename, bytes, 0o700)?;

        let version_dir = self.root.join(spec.binary_name()).join(version);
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
        ensure_engine_version(spec.binary_name(), version)?;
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
                    binary: spec.binary_name().to_owned(),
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
        ensure_engine_version(spec.binary_name(), version)?;
        validate_no_parent_dir(&self.root, "sink process cache root")?;
        let path = self.entry_path(spec, version, expected);
        verify_existing_cache_ancestors(&self.root, &path)?;
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SinkProcessError::NotFound {
                    binary: spec.binary_name().to_owned(),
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
            binary: spec.binary_name().to_owned(),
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
            binary: spec.binary_name().to_owned(),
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

pub(super) fn default_search_dirs_with(
    override_dir: Option<&str>,
    executable: Option<&Path>,
) -> Vec<PathBuf> {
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
