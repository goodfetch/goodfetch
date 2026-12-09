//! The Plugin store (ADR 0033, spec #596): the installed Plugins' unpacked
//! bundles in Goodfetch home, which both Products share, one folder per
//! Plugin named by its name and, in it, one folder named by its version
//! that holds the bundle, its manifest at its root:
//!
//! ```text
//! <home>/plugins/<name>/<version>/goodfetch-plugin.json
//! ```
//!
//! It resolves a Plugin's name to its bundle and its manifest, read as any
//! decoded input (ADR 0127), lists the settings schemas the installed
//! Plugins declare, which `config.explain` answers, and adds a Plugin
//! `plugin add` unpacked into a staging folder beside it, moved into place
//! whole (issue 889). Updating and removing a Plugin (issue 928), the
//! lockfile's digest and the approvals in Operator policy (issue 900) are
//! theirs.
//!
//! It reads the file system, so it blocks: call it from the tasks module's
//! blocking policy, never on an async worker.
#![expect(
    clippy::disallowed_methods,
    reason = "the store is read on the tasks module's blocking policy, never on an async worker"
)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind, Pinner};
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::formats::{Compatibility, Rule};
use goodfetch_protocol::plugin::index::{ConformanceResult, SignerIdentity};
use goodfetch_protocol::plugin::lockfile::PluginLockfile;
use goodfetch_protocol::plugin::{
    FILE_NAME, MANIFEST_VERSION, ManifestError, PluginKindName, PluginManifest, Runtime,
};
use goodfetch_protocol::recipe::RECIPE_MANIFEST_FILE;
use goodfetch_protocol::settings::PluginSettingsSchema;

/// The Plugin store at one folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginStore {
    folder: PathBuf,
}

/// An installed Plugin: its unpacked bundle and the manifest at its root.
#[derive(Clone, Debug)]
pub struct Installed {
    /// The bundle's folder, `<name>/<version>` in the store.
    pub bundle: PathBuf,
    /// Its manifest, read and held to what its kinds allow.
    pub manifest: PluginManifest,
    /// The digest of the image index `plugin add` added it from,
    /// `sha256:<hex>`, recorded beside the bundle as
    /// `<name>/<version>.digest`; none for a Plugin placed in the store
    /// otherwise, which an Operator policy's pin refuses.
    pub digest: Option<String>,
    /// The verified signer identity recorded beside the bundle as
    /// `<name>/<version>.signer` when `plugin add` / `plugin update` verified
    /// provenance attestation.
    pub signer: Option<SignerIdentity>,
    /// Local conformance suite results recorded beside the bundle as
    /// `<name>/<version>.conformance` by `plugin test` (ADR 0033, issue 212).
    pub conformance: Vec<ConformanceResult>,
}

/// The file beside the bundle `bundle` that records its digest.
fn digest_file(bundle: &Path) -> PathBuf {
    let mut file = bundle.as_os_str().to_owned();
    file.push(".digest");
    PathBuf::from(file)
}

/// The file beside the bundle `bundle` that records its verified signer.
fn signer_file(bundle: &Path) -> PathBuf {
    let mut file = bundle.as_os_str().to_owned();
    file.push(".signer");
    PathBuf::from(file)
}

/// The file beside the bundle `bundle` that records its local `plugin test`
/// conformance results.
fn conformance_file(bundle: &Path) -> PathBuf {
    let mut file = bundle.as_os_str().to_owned();
    file.push(".conformance");
    PathBuf::from(file)
}

/// Whether `entry`, of a Plugin's folder, records bundle metadata (`.digest`,
/// `.signer` or `.conformance`) rather than holding a version folder.
fn is_metadata_file(entry: &fs::DirEntry) -> bool {
    entry.file_type().is_ok_and(|kind| kind.is_file())
        && entry
            .path()
            .extension()
            .is_some_and(|it| it == "digest" || it == "signer" || it == "conformance")
}

/// The digest recorded beside `bundle`, none when nothing records it.
fn recorded_digest(name: &str, bundle: &Path) -> Result<Option<String>, StoreError> {
    match fs::read_to_string(digest_file(bundle)) {
        Ok(digest) => Ok(Some(digest.trim().to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(StoreError::Unreadable {
            name: name.to_owned(),
            source,
        }),
    }
}

/// The verified signer recorded beside `bundle`, none when nothing records it.
fn recorded_signer(name: &str, bundle: &Path) -> Result<Option<SignerIdentity>, StoreError> {
    match fs::read_to_string(signer_file(bundle)) {
        Ok(raw) => match serde_json::from_str::<SignerIdentity>(&raw) {
            Ok(signer) => Ok(Some(signer)),
            Err(error) => {
                tracing::warn!(plugin = name, %error, "ignoring unreadable Plugin signer record");
                Ok(None)
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(StoreError::Unreadable {
            name: name.to_owned(),
            source,
        }),
    }
}

/// The local `plugin test` conformance results recorded beside `bundle`, empty
/// when none have been recorded yet.
fn recorded_conformance(name: &str, bundle: &Path) -> Result<Vec<ConformanceResult>, StoreError> {
    match fs::read_to_string(conformance_file(bundle)) {
        Ok(raw) => match serde_json::from_str::<Vec<ConformanceResult>>(&raw) {
            Ok(results) => Ok(results),
            Err(error) => {
                tracing::warn!(
                    plugin = name,
                    %error,
                    "ignoring unreadable Plugin conformance record"
                );
                Ok(Vec::new())
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(source) => Err(StoreError::Unreadable {
            name: name.to_owned(),
            source,
        }),
    }
}

/// Why a name resolves to no Plugin of the store. Its text names the
/// Plugin, never a path of the user's.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The name would name another folder than one of the store's.
    #[error("`{0}` is no Plugin's name: it holds a path")]
    Name(String),
    /// No Plugin of the name is installed.
    #[error("no Plugin `{0}` is installed")]
    NotInstalled(String),
    /// The Plugin's folder holds no version, or more than one.
    #[error("the Plugin `{name}` has {versions} versions installed, where the store holds one")]
    Versions {
        /// The Plugin's name.
        name: String,
        /// How many versions its folder holds.
        versions: usize,
    },
    /// Its folder or its manifest cannot be read.
    #[error("the Plugin `{name}`'s files cannot be read: {source}")]
    Unreadable {
        /// The Plugin's name.
        name: String,
        /// The OS's error.
        source: io::Error,
    },
    /// Its manifest does not read, or declares what its kinds refuse.
    #[error("the Plugin `{name}`'s manifest: {source}")]
    Manifest {
        /// The Plugin's name.
        name: String,
        /// Why.
        source: ManifestError,
    },
    /// Its manifest is of a version this engine does not read.
    #[error(
        "the Plugin `{name}`'s manifest is of version {found}, which this engine, reading {MANIFEST_VERSION}, does not read ({compatibility:?})"
    )]
    ManifestVersion {
        /// The Plugin's name.
        name: String,
        /// The version its manifest is of.
        found: ProtocolVersion,
        /// How it stands against this engine's reader.
        compatibility: Compatibility,
    },
    /// Its manifest names another Plugin than its folder does.
    #[error("the manifest in the Plugin `{name}`'s folder names the Plugin `{named}`")]
    Misnamed {
        /// The folder's name.
        name: String,
        /// The name its manifest gives.
        named: String,
    },
    /// It is installed, and implements no kind the caller asked for.
    #[error("the Plugin `{name}` is no {kind} Plugin")]
    Kind {
        /// The Plugin's name.
        name: String,
        /// The kind asked for.
        kind: PluginKindName,
    },
    /// Its manifest's version would name another folder than one of the
    /// Plugin's.
    #[error("the Plugin `{name}`'s version `{version}` holds a path")]
    Version {
        /// The Plugin's name.
        name: String,
        /// The version its manifest gives.
        version: String,
    },
    /// A version of the Plugin is installed already, which `plugin update`
    /// replaces (issue 928).
    #[error("the Plugin `{name}` is installed already, at version {version}")]
    Installed {
        /// The Plugin's name.
        name: String,
        /// The version installed.
        version: String,
    },
    /// No installed Secret provider Plugin declares the requested scheme.
    #[error("no installed Secret provider Plugin declares the scheme `{0}`")]
    NoScheme(String),
    /// Another installed Secret provider Plugin already claims the scheme
    /// (ADRs 0015 and 0033).
    #[error(
        "the Secret provider scheme `{scheme}` is already claimed by the installed Plugin `{existing}`"
    )]
    SchemeConflict {
        /// The conflicting scheme.
        scheme: String,
        /// The installed Plugin(s) already claiming it.
        existing: String,
    },
}

/// Which source pinned a Plugin's expected digest when validating a Recipe's
/// `plugins` field (ADR 0033, issue 935).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipePinSource {
    /// Operator policy (`plugins.<name>.digest`) pinned the digest and won
    /// over both the lockfile and the Recipe.
    OperatorPolicy,
    /// The Plugin lockfile (`goodfetch-plugins.lock`) pinned the digest and
    /// won over the Recipe.
    Lockfile,
    /// Neither Operator policy nor the lockfile pinned the Plugin, so the
    /// Recipe's own digest is the pin.
    Recipe,
}

/// Why a Recipe's `plugins` digest pin failed validation against Operator
/// policy, the Plugin lockfile, and the Plugin store (ADR 0033, issue 935).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Plugin `{name}` pinned to `{locked}` by {source_label} does not match `{found}`")]
pub struct RecipePluginMismatch {
    /// The Plugin's name.
    pub name: String,
    /// The winning pinned digest (Operator policy > lockfile > Recipe).
    pub locked: String,
    /// The mismatching digest (either the Recipe's digest when checked against
    /// Operator policy/lockfile, the installed Plugin's digest, or a reason
    /// such as `unpinned` / missing installation).
    pub found: String,
    /// Which source supplied `locked`.
    pub pin_source: RecipePinSource,
    /// Human-readable label naming the pin source (e.g. `"operator_policy"`,
    /// the lockfile path, or `"goodfetch-recipe.toml"`).
    pub source_label: String,
    /// Actionable fix hint.
    pub fix: String,
}

impl PluginStore {
    /// The store at `folder`, the Goodfetch home's `plugins`.
    #[must_use]
    pub fn new(folder: PathBuf) -> Self {
        Self { folder }
    }

    /// Its folder.
    #[must_use]
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The installed Plugin `name` of the kind `kind`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when `name` holds a path, no Plugin of the name is
    /// installed, its folder holds other than one version, its manifest
    /// cannot be read, is of a version this engine does not read or names
    /// another Plugin, or the Plugin is not of the kind `kind`.
    pub fn resolve(&self, name: &str, kind: &PluginKindName) -> Result<Installed, StoreError> {
        let installed = self.installed(name)?;
        if !installed.manifest.kinds.contains(kind) {
            return Err(StoreError::Kind {
                name: name.to_owned(),
                kind: *kind,
            });
        }
        Ok(installed)
    }

    /// The installed Secret provider Plugin claiming `scheme` (ADRs 0015 and
    /// 0033).
    ///
    /// # Errors
    ///
    /// [`StoreError::NoScheme`] when no installed Secret provider declares
    /// `scheme`, [`StoreError::SchemeConflict`] when more than one does, or
    /// [`StoreError::Unreadable`] when the store folder cannot be listed.
    pub fn resolve_secret_scheme(&self, scheme: &str) -> Result<Installed, StoreError> {
        let mut matches: Vec<Installed> = self
            .installed_all()
            .map_err(|source| StoreError::Unreadable {
                name: format!("secret:{scheme}"),
                source,
            })?
            .into_iter()
            .filter(|installed| {
                installed.manifest.kinds.contains(&PluginKindName::SECRET)
                    && installed.manifest.scheme.as_deref() == Some(scheme)
            })
            .collect();
        match matches.len() {
            0 => Err(StoreError::NoScheme(scheme.to_owned())),
            1 => Ok(matches.remove(0)),
            _ => {
                let existing = matches
                    .iter()
                    .map(|installed| installed.manifest.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(StoreError::SchemeConflict {
                    scheme: scheme.to_owned(),
                    existing,
                })
            }
        }
    }

    /// Checks that installing or updating `plugin_name` with `manifest` does
    /// not claim a Secret provider scheme already owned by another installed
    /// Secret provider Plugin (ADRs 0015 and 0033).
    ///
    /// # Errors
    ///
    /// [`StoreError::SchemeConflict`] when another installed Secret provider
    /// already claims `manifest.scheme`, or [`StoreError::Unreadable`] when
    /// the store folder cannot be listed.
    pub fn check_scheme_conflict(
        &self,
        plugin_name: &str,
        manifest: &PluginManifest,
    ) -> Result<(), StoreError> {
        if !manifest.kinds.contains(&PluginKindName::SECRET) {
            return Ok(());
        }
        let Some(scheme) = manifest.scheme.as_deref() else {
            return Ok(());
        };
        let installed = self
            .installed_all()
            .map_err(|source| StoreError::Unreadable {
                name: plugin_name.to_owned(),
                source,
            })?;
        if let Some(other) = installed.into_iter().find(|entry| {
            entry.manifest.name != plugin_name
                && entry.manifest.kinds.contains(&PluginKindName::SECRET)
                && entry.manifest.scheme.as_deref() == Some(scheme)
        }) {
            return Err(StoreError::SchemeConflict {
                scheme: scheme.to_owned(),
                existing: other.manifest.name,
            });
        }
        Ok(())
    }

    /// Every installed Plugin in the store that resolves cleanly, sorted by
    /// name. A Plugin that does not resolve is skipped with a `warn`; no
    /// store yields an empty list.
    ///
    /// # Errors
    ///
    /// The OS's error when the store's folder cannot be listed.
    pub fn installed_all(&self) -> io::Result<Vec<Installed>> {
        let entries = match fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut names = entries
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names
            .into_iter()
            .filter_map(|name| match self.installed(&name) {
                Ok(installed) => Some(installed),
                Err(error) => {
                    tracing::warn!(%error, "an installed Plugin cannot be read");
                    None
                }
            })
            .collect())
    }

    /// Each installed Plugin whose manifest declares a `settings_schema`,
    /// by name, with its version and that schema. A Plugin that does not
    /// resolve is left out, why logged at `warn`; no store, none.
    ///
    /// # Errors
    ///
    /// The OS's error when the store's folder cannot be listed.
    pub fn settings_schemas(&self) -> io::Result<Vec<PluginSettingsSchema>> {
        Ok(self
            .installed_all()?
            .into_iter()
            .filter_map(|Installed { manifest, .. }| {
                manifest.settings_schema.map(|schema| PluginSettingsSchema {
                    name: manifest.name,
                    version: manifest.version,
                    schema,
                })
            })
            .collect())
    }

    /// Every Plugin runtime artifact declared by any installed Plugin in
    /// the store for `platform`, for cache clean-up pinning (ADRs 0033 and
    /// 0098).
    ///
    /// # Errors
    ///
    /// The OS's error when the store's folder cannot be listed.
    pub fn declared_runtimes(&self, platform: &str) -> io::Result<Vec<ArtifactId>> {
        let mut ids: Vec<ArtifactId> = self
            .installed_all()?
            .into_iter()
            .filter_map(|installed| runtime_artifact_id(&installed.manifest.runtime, platform))
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Every installed Plugin whose manifest declares `runtime`, as
    /// [`Pinner::Plugin`]s sorted by name and version.
    pub fn pinners_for_runtime(&self, runtime: &Runtime) -> Vec<Pinner> {
        if *runtime == Runtime::None {
            return Vec::new();
        }
        self.installed_all()
            .unwrap_or_default()
            .into_iter()
            .filter(|installed| installed.manifest.runtime == *runtime)
            .map(|installed| Pinner::Plugin {
                name: installed.manifest.name,
                version: installed.manifest.version,
            })
            .collect()
    }

    /// A new, empty folder beside the store's, on its file system, for a
    /// bundle to be unpacked into and then [`add`](Self::add)ed; it is
    /// removed with all it still holds when dropped. Being outside the
    /// store's folder, it is never read as a Plugin.
    ///
    /// # Errors
    ///
    /// The OS's error when the folder cannot be made.
    pub fn staging(&self) -> io::Result<tempfile::TempDir> {
        let beside = self.folder.parent().unwrap_or(&self.folder);
        fs::create_dir_all(beside)?;
        tempfile::Builder::new()
            .prefix(".plugin-staging-")
            .tempdir_in(beside)
    }

    /// Adds the Plugin `name` whose bundle is unpacked at `staged`, a
    /// folder of [`staging`](Self::staging), from the image index of
    /// `digest`: its manifest is read, must name `name` and a version that
    /// names one folder, the digest is recorded beside where the bundle
    /// goes, and the folder is moved whole to `<name>/<version>`, so the
    /// store never holds part of a bundle.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when `name` or the version holds a path, the manifest
    /// cannot be read, is of a version this engine does not read or names
    /// another Plugin, a version of the Plugin is installed already, or the
    /// folder cannot be moved.
    pub fn add(&self, name: &str, staged: &Path, digest: &str) -> Result<Installed, StoreError> {
        let manifest = validate_staged(name, staged)?;
        self.check_scheme_conflict(name, &manifest)?;
        match self.installed(name) {
            Ok(installed) => {
                return Err(StoreError::Installed {
                    name: name.to_owned(),
                    version: installed.manifest.version,
                });
            }
            Err(StoreError::NotInstalled(_) | StoreError::Versions { versions: 0, .. }) => {}
            Err(error) => return Err(error),
        }
        let unreadable = |source| StoreError::Unreadable {
            name: name.to_owned(),
            source,
        };
        let folder = self.folder.join(name);
        fs::create_dir_all(&folder).map_err(unreadable)?;
        let bundle = folder.join(&manifest.version);
        let recorded = digest_file(&bundle);
        fs::write(&recorded, digest).map_err(unreadable)?;
        if let Err(error) = fs::rename(staged, &bundle) {
            if let Err(left) = fs::remove_file(&recorded) {
                tracing::warn!(error = %left, "a Plugin's digest record outlived its failed add");
            }
            return Err(unreadable(error));
        }
        Ok(Installed {
            bundle,
            manifest,
            digest: Some(digest.to_owned()),
            signer: None,
            conformance: Vec::new(),
        })
    }

    /// Persists the verified [`SignerIdentity`] beside an installed `bundle`
    /// so runtime revocation enforcement knows the signer even when the Plugin
    /// is later delisted from the index (ADR 0033, issue 911).
    ///
    /// # Errors
    ///
    /// Returns the OS I/O error if writing `<bundle>.signer` fails.
    pub fn record_signer(&self, bundle: &Path, signer: &SignerIdentity) -> io::Result<()> {
        let _ = self;
        let json = serde_json::to_vec(signer).map_err(io::Error::other)?;
        fs::write(signer_file(bundle), json)
    }

    /// Records a local `plugin test` [`ConformanceResult`] beside an installed
    /// `bundle`, replacing any earlier record for the same suite name so
    /// `plugin list` shows the latest capability outcomes (ADR 0033, issue 212).
    ///
    /// # Errors
    ///
    /// Returns the OS I/O error if reading or writing `<bundle>.conformance` fails.
    pub fn record_conformance(&self, bundle: &Path, result: ConformanceResult) -> io::Result<()> {
        let _ = self;
        let path = conformance_file(bundle);
        let mut results: Vec<ConformanceResult> = match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str(&raw) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "overwriting unreadable Plugin conformance record",
                    );
                    Vec::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        if let Some(existing) = results.iter_mut().find(|item| item.suite == result.suite) {
            *existing = result;
        } else {
            results.push(result);
        }
        results.sort_by(|left, right| left.suite.cmp(&right.suite));
        let json = serde_json::to_vec_pretty(&results).map_err(io::Error::other)?;
        crate::durable::replace(&path, &json)
    }

    /// Replaces the currently installed version of `name` with the bundle
    /// unpacked at `staged` (from `digest`), leaving the previous version
    /// intact if validation or moving fails (ADR 0033, issue 924).
    ///
    /// # Errors
    ///
    /// [`StoreError`] when `name` or the version holds a path, the manifest
    /// cannot be read, is of a version this engine does not read or names
    /// another Plugin, or the folder cannot be moved.
    pub fn replace(
        &self,
        name: &str,
        staged: &Path,
        digest: &str,
    ) -> Result<Installed, StoreError> {
        let manifest = validate_staged(name, staged)?;
        self.check_scheme_conflict(name, &manifest)?;
        let previous = match self.installed(name) {
            Ok(old) => Some(old),
            Err(StoreError::NotInstalled(_)) => None,
            Err(error) => return Err(error),
        };
        let unreadable = |source| StoreError::Unreadable {
            name: name.to_owned(),
            source,
        };
        let folder = self.folder.join(name);
        fs::create_dir_all(&folder).map_err(unreadable)?;
        let bundle = folder.join(&manifest.version);
        let recorded = digest_file(&bundle);

        let same_version = previous.as_ref().is_some_and(|old| old.bundle == bundle);
        if same_version {
            let backup_dir = self.staging().map_err(unreadable)?;
            let backup = backup_dir.path().join("old");
            fs::rename(&bundle, &backup).map_err(unreadable)?;
            if let Err(error) = fs::rename(staged, &bundle) {
                let _ = fs::rename(&backup, &bundle);
                return Err(unreadable(error));
            }
            if let Err(error) = fs::write(&recorded, digest) {
                let _ = fs::remove_dir_all(&bundle);
                let _ = fs::rename(&backup, &bundle);
                return Err(unreadable(error));
            }
            let _ = fs::remove_file(signer_file(&bundle));
            let _ = fs::remove_file(conformance_file(&bundle));
            drop(backup_dir);
        } else {
            fs::write(&recorded, digest).map_err(unreadable)?;
            if let Err(error) = fs::rename(staged, &bundle) {
                let _ = fs::remove_file(&recorded);
                return Err(unreadable(error));
            }
            if let Some(old) = previous {
                let _ = fs::remove_dir_all(&old.bundle);
                let _ = fs::remove_file(digest_file(&old.bundle));
                let _ = fs::remove_file(signer_file(&old.bundle));
                let _ = fs::remove_file(conformance_file(&old.bundle));
            }
        }
        Ok(Installed {
            bundle,
            manifest,
            digest: Some(digest.to_owned()),
            signer: None,
            conformance: Vec::new(),
        })
    }

    /// Removes the installed Plugin `name` from the store, returning `true`
    /// if a folder was deleted and `false` if it was not installed
    /// (ADR 0033, issue 928).
    ///
    /// # Errors
    ///
    /// [`StoreError::Name`] when `name` holds a path, or
    /// [`StoreError::Unreadable`] if the folder cannot be removed.
    pub fn remove(&self, name: &str) -> Result<bool, StoreError> {
        if !is_one_folder(name) {
            return Err(StoreError::Name(name.to_owned()));
        }
        let folder = self.folder.join(name);
        match fs::remove_dir_all(&folder) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(StoreError::Unreadable {
                name: name.to_owned(),
                source,
            }),
        }
    }

    /// The installed Plugin `name`, of any kind.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when `name` holds a path, no Plugin of the name is
    /// installed, its folder holds other than one version, or its manifest
    /// cannot be read.
    pub fn installed(&self, name: &str) -> Result<Installed, StoreError> {
        let unreadable = |source| StoreError::Unreadable {
            name: name.to_owned(),
            source,
        };
        if !is_one_folder(name) {
            return Err(StoreError::Name(name.to_owned()));
        }
        let folder = self.folder.join(name);
        let versions = match fs::read_dir(&folder) {
            Ok(entries) => entries
                .filter_map(|entry| match entry {
                    Ok(entry) if is_metadata_file(&entry) => None,
                    entry => Some(entry.map(|entry| entry.path())),
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(unreadable)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotInstalled(name.to_owned()));
            }
            Err(error) => return Err(unreadable(error)),
        };
        let [bundle] =
            <[PathBuf; 1]>::try_from(versions).map_err(|versions| StoreError::Versions {
                name: name.to_owned(),
                versions: versions.len(),
            })?;
        let manifest = read_manifest(name, &bundle)?;
        if manifest.name != name {
            return Err(StoreError::Misnamed {
                name: name.to_owned(),
                named: manifest.name,
            });
        }
        let digest = recorded_digest(name, &bundle)?;
        let signer = recorded_signer(name, &bundle)?;
        let conformance = recorded_conformance(name, &bundle)?;
        Ok(Installed {
            bundle,
            manifest,
            digest,
            signer,
            conformance,
        })
    }

    /// Validates every third-party Plugin digest named in a Recipe's `plugins`
    /// field when a Run starts from the Recipe (ADR 0033, issue 935).
    ///
    /// Precedence is fail-closed: **Operator policy > Plugin lockfile > Recipe**.
    /// - When Operator policy (`operator_policy_digests`) or `lockfile` pins
    ///   `name` to digest `P`, their pin wins: the Recipe's digest `R` must
    ///   equal `P` AND the installed Plugin's digest `I` must equal `P`.
    /// - When neither pins `name`, the Recipe's digest `R` is the pin and `I`
    ///   must equal `R`.
    /// - Missing, unreadable, or unpinned (no `.digest` record) installations
    ///   fail closed with [`RecipePluginMismatch`].
    ///
    /// # Errors
    ///
    /// Returns [`RecipePluginMismatch`] (translated to `plugin_digest_mismatch`
    /// at Run start) for the first Plugin whose Recipe pin or installed bundle
    /// disagrees with the winning pin.
    pub fn validate_recipe_plugins(
        &self,
        recipe_plugins: &BTreeMap<String, String>,
        operator_policy_digests: &BTreeMap<String, String>,
        lockfile: &PluginLockfile,
        lockfile_label: &str,
    ) -> Result<(), Box<RecipePluginMismatch>> {
        for (name, recipe_digest) in recipe_plugins {
            let (pin_source, pinned, source_label) =
                if let Some(policy_digest) = operator_policy_digests.get(name) {
                    (
                        RecipePinSource::OperatorPolicy,
                        policy_digest.as_str(),
                        "operator_policy".to_owned(),
                    )
                } else if let Some(locked) = lockfile.locked(name) {
                    (
                        RecipePinSource::Lockfile,
                        locked.digest.as_str(),
                        lockfile_label.to_owned(),
                    )
                } else {
                    (
                        RecipePinSource::Recipe,
                        recipe_digest.as_str(),
                        RECIPE_MANIFEST_FILE.to_owned(),
                    )
                };

            if recipe_digest != pinned {
                return Err(Box::new(RecipePluginMismatch {
                    name: name.clone(),
                    locked: pinned.to_owned(),
                    found: recipe_digest.clone(),
                    pin_source,
                    source_label,
                    fix: format!(
                        "Update the Recipe's `plugins.{name}` to `{pinned}`, or update the higher-precedence pin to `{recipe_digest}`."
                    ),
                }));
            }

            let installed = match self.installed(name) {
                Ok(installed) => installed,
                Err(error) => {
                    return Err(Box::new(RecipePluginMismatch {
                        name: name.clone(),
                        locked: pinned.to_owned(),
                        found: error.to_string(),
                        pin_source,
                        source_label,
                        fix: format!(
                            "Install `{name}` at `{pinned}` with `plugin add <reference>@{pinned}`."
                        ),
                    }));
                }
            };

            let Some(installed_digest) = installed.digest.as_deref() else {
                return Err(Box::new(RecipePluginMismatch {
                    name: name.clone(),
                    locked: pinned.to_owned(),
                    found: "unpinned".to_owned(),
                    pin_source,
                    source_label,
                    fix: format!(
                        "Reinstall `{name}` at `{pinned}` with `plugin add <reference>@{pinned}`."
                    ),
                }));
            };

            if installed_digest != pinned {
                return Err(Box::new(RecipePluginMismatch {
                    name: name.clone(),
                    locked: pinned.to_owned(),
                    found: installed_digest.to_owned(),
                    pin_source,
                    source_label,
                    fix: format!(
                        "Install `{name}` at `{pinned}` with `plugin update` or `plugin add <reference>@{pinned}`."
                    ),
                }));
            }
        }
        Ok(())
    }
}

/// The [`ArtifactId`] for `runtime` on `platform`, or `None` for
/// [`Runtime::None`].
pub fn runtime_artifact_id(runtime: &Runtime, platform: &str) -> Option<ArtifactId> {
    let (name, version) = match runtime {
        Runtime::None => return None,
        Runtime::Node { version } => ("node", version),
        Runtime::Python { version } => ("python", version),
    };
    Some(ArtifactId {
        kind: ArtifactKind::PluginRuntime,
        name: name.to_owned(),
        build: format!("{version}-{platform}"),
    })
}

/// Checks that `name`, the staged manifest's declared name and its version each
/// name a single folder and match before installing or replacing a bundle.
fn validate_staged(name: &str, staged: &Path) -> Result<PluginManifest, StoreError> {
    if !is_one_folder(name) {
        return Err(StoreError::Name(name.to_owned()));
    }
    let manifest = read_manifest(name, staged)?;
    if manifest.name != name {
        return Err(StoreError::Misnamed {
            name: name.to_owned(),
            named: manifest.name,
        });
    }
    if !is_one_folder(&manifest.version) {
        return Err(StoreError::Version {
            name: name.to_owned(),
            version: manifest.version,
        });
    }
    Ok(manifest)
}

/// The manifest at the root of the Plugin `name`'s bundle `bundle`.
pub(crate) fn read_manifest(name: &str, bundle: &Path) -> Result<PluginManifest, StoreError> {
    let json = fs::read(bundle.join(FILE_NAME)).map_err(|source| StoreError::Unreadable {
        name: name.to_owned(),
        source,
    })?;
    let manifest_error = |source| StoreError::Manifest {
        name: name.to_owned(),
        source,
    };
    let found = PluginManifest::version_of(&json).map_err(manifest_error)?;
    match Rule::Default.compatibility(MANIFEST_VERSION, found) {
        Compatibility::Compatible => PluginManifest::read(&json).map_err(manifest_error),
        compatibility => Err(StoreError::ManifestVersion {
            name: name.to_owned(),
            found,
            compatibility,
        }),
    }
}

/// Whether `name` names one folder in the store's: one normal path
/// component.
fn is_one_folder(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) && !name.contains(['/', '\\'])
}

#[cfg(test)]
mod tests;
