//! Encrypted per-install, per-major Saved identity store (ADRs 0015, 0035,
//! 0056, 0089 and 0098; ticket #736).
//!
//! Size: one cohesive store concern (schema, OS writer lock, per-identity AEAD
//! encryption, and CRUD/expiry queries for `saved-identities.sqlite`).
//!
//! Each Product major has one SQLite store (`saved-identities.sqlite`) shared
//! by both Collie and Foxhound, recording the lowest minor of its major that
//! can use it (`lowest_minor::Opener`). Every secret field (cookies,
//! `localStorage`, `IndexedDB`, OPFS, identity seed, proxy binding, and
//! narrowing) is sealed with XChaCha20-Poly1305 under
//! a per-identity random 256-bit data key, wrapped under HKDF-SHA256 of the
//! key-encryption key that `run_state.key_reference` names. `PRAGMA
//! secure_delete = ON` zeroes freed pages on replacement or deletion, files
//! are restricted to mode `0600` on Unix so other OS users cannot read them,
//! and writes serialize under an install-wide exclusive file lock
//! (`saved-identities.lock`) beside the store.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use data_encoding::BASE64;
use goodfetch_protocol::catalog::{ProtocolVersion, schema_of};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::{Format, Rule, Storage};
use goodfetch_protocol::group::BackupSavedIdentity;
use goodfetch_protocol::page::identity::{DomainCookieExpiry, SavedIdentityInfo};
use goodfetch_protocol::session_export::SavedProxyBinding;
use rusqlite::{Connection, OptionalExtension as _, Row, params};
use secrecy::SecretString;
use secrecy::zeroize::Zeroizing;
use tokio::sync::watch;

use crate::hostile_input::read_file_capped_blocking;
use crate::lowest_minor::{self, Opener, Refusal, SqliteOpener, Transaction};
use crate::response_cache::{ResponseCache, ResponseCacheError};
use crate::run_key::KeyError;
use crate::run_key::sealing::{
    KEY_LENGTH, SAVED_IDENTITY, open_identity_binding, open_identity_payload,
    seal_identity_binding, seal_identity_payload,
};
use crate::run_state::RunStateError;
use crate::sqlite_store::{
    self, Access, Durability, File, Folder, KeptStore, Opening, StoreFile, Wait,
};
use crate::stored_time::StoredTime;
use crate::tasks::{ActorStopped, TaskOwner};

mod sweep;

pub use sweep::record_expired_deletions;

/// The Saved identity store's format (ADR 0098): a shared store per Product
/// major that records the lowest minor of its major that can use it.
pub const SAVED_IDENTITY_STORE: Format = Format {
    name: "saved-identity-store",
    version: ProtocolVersion { major: 0, minor: 1 },
    storage: Storage::Sqlite,
    rule: Rule::SharedStore,
    hello_from: &[],
    schema: schema_of::<SavedIdentityInfo>,
};

const SCHEMA: &[&str] = &[
    lowest_minor::FORMAT_TABLE,
    "CREATE TABLE IF NOT EXISTS saved_identities (
        name TEXT NOT NULL PRIMARY KEY,
        access_mode TEXT NOT NULL,
        browser_family TEXT NOT NULL,
        user_agent TEXT,
        locale TEXT,
        timezone_id TEXT,
        proxy_bound INTEGER NOT NULL DEFAULT 0,
        machine_binding TEXT,
        was_lent INTEGER NOT NULL DEFAULT 0,
        source_kind TEXT,
        domains TEXT NOT NULL,
        domain_expiries TEXT NOT NULL DEFAULT '[]',
        cookie_count INTEGER NOT NULL,
        origin_count INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        last_used_at TEXT NOT NULL,
        wrapped_key BLOB NOT NULL,
        key_reference TEXT NOT NULL,
        sealed_payload BLOB NOT NULL,
        sealed_binding BLOB NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS cookie_expiry_notifications (
        name TEXT NOT NULL PRIMARY KEY,
        earliest_expiry TEXT NOT NULL,
        sent_at TEXT NOT NULL
    ) STRICT",
];

const COLUMNS: &str = "name, access_mode, browser_family, user_agent, locale, \
    timezone_id, proxy_bound, machine_binding, was_lent, source_kind, domains, domain_expiries, \
    cookie_count, origin_count, created_at, updated_at, last_used_at, wrapped_key, key_reference, \
    sealed_payload, sealed_binding";

/// Error from the Saved identity store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// SQLite or store-format failure (including `lowest_minor` refusal).
    #[error(transparent)]
    State(#[from] RunStateError),
    /// The install-wide lock file could not be acquired.
    #[error("could not acquire Saved identity store lock `{path}`: {message}")]
    Lock {
        /// Lock file path.
        path: PathBuf,
        /// OS error message.
        message: String,
    },
    /// Sealing or unsealing a secret payload or data key failed.
    #[error(transparent)]
    Crypto(#[from] KeyError),
    /// Stored metadata JSON was corrupt.
    #[error("corrupt Saved identity metadata for `{name}`: {message}")]
    Corrupt {
        /// Identity name.
        name: String,
        /// Parse error message.
        message: String,
    },
    /// Clearing the Saved identity's Response cache partition failed.
    #[error(
        "could not clear the Response cache partition for Saved identity `{name}`: {source}; retry `identity.delete` or run `cache clear --partition {name}`"
    )]
    ResponseCache {
        /// Saved identity name whose Response cache partition could not be cleared.
        name: String,
        /// Underlying Response cache failure.
        #[source]
        source: ResponseCacheError,
    },
}

/// Narrowing settings (`stealth.identity.os`, `.device`, `.brand`) active when
/// a `stealth` Session was saved, sealed inside `sealed_binding` so reuse
/// regenerates the exact same Identity profile (ADR 0035).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedIdentityNarrowing {
    /// Effective `stealth.identity.os` values when saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub os: Vec<String>,
    /// Effective `stealth.identity.device` values when saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub device: Vec<String>,
    /// Effective `stealth.identity.brand` values when saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub brand: Vec<String>,
}

/// Encrypted binding payload sealed per Saved identity under its data key
/// (`sealed_binding`), keeping `identity_seed`, `proxy_binding` (including
/// `sticky_session`), and `narrowing` out of plaintext SQLite columns and
/// binding plaintext metadata (`access_mode`, `browser_family`, `user_agent`,
/// `locale`, `timezone_id`, `machine_binding`, `was_lent`, `proxy_bound`)
/// against row tampering (ADRs 0015, 0035, 0056, 0089).
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedBinding {
    identity_seed: u64,
    access_mode: String,
    browser_family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timezone_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_binding: Option<SavedProxyBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine_binding: Option<String>,
    #[serde(default)]
    was_lent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    narrowing: Option<SavedIdentityNarrowing>,
}

/// Metadata + opaque secret payload bytes to save into the store.
#[derive(Clone)]
pub struct NewSavedIdentity {
    /// Unique name within this Product major.
    pub name: String,
    /// Access mode (`standard`, `stealth`, `identified`).
    pub access_mode: String,
    /// Identity profile seed.
    pub identity_seed: u64,
    /// Browser family (`chromium`, `firefox`, `webkit`).
    pub browser_family: String,
    /// Effective user agent, if recorded.
    pub user_agent: Option<String>,
    /// Effective BCP 47 locale, if recorded.
    pub locale: Option<String>,
    /// Effective IANA timezone ID, if recorded.
    pub timezone_id: Option<String>,
    /// Proxy binding, or `None` for direct egress.
    pub proxy_binding: Option<SavedProxyBinding>,
    /// `stealth.identity.*` narrowing active when saved, if generated.
    pub narrowing: Option<SavedIdentityNarrowing>,
    /// Machine identity binding, when direct-egress imported.
    pub machine_binding: Option<String>,
    /// Whether replacing an existing identity should preserve its
    /// `machine_binding` when `self.machine_binding` is `None` (ADR 0035).
    pub preserve_existing_machine_binding: bool,
    /// Whether the Session was lent via `page.lend()` (ADR 0089).
    pub was_lent: bool,
    /// Source kind when imported, `None` when saved from a Session.
    pub source_kind: Option<String>,
    /// Distinct non-secret domain names held in cookies/origins.
    pub domains: BTreeSet<String>,
    /// Earliest persistent cookie expiry per domain, sorted by domain.
    pub domain_expiries: Vec<DomainCookieExpiry>,
    /// Cookie count.
    pub cookie_count: u64,
    /// Origin count.
    pub origin_count: u64,
    /// Plaintext secret payload bytes (cookies + storage JSON) to encrypt.
    pub payload_plaintext: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for NewSavedIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewSavedIdentity")
            .field("name", &self.name)
            .field("access_mode", &self.access_mode)
            .field("identity_seed", &"[redacted]")
            .field("browser_family", &self.browser_family)
            .field("user_agent", &self.user_agent)
            .field("locale", &self.locale)
            .field("timezone_id", &self.timezone_id)
            .field("proxy_bound", &self.proxy_binding.is_some())
            .field("narrowing", &self.narrowing)
            .field("machine_binding", &self.machine_binding)
            .field(
                "preserve_existing_machine_binding",
                &self.preserve_existing_machine_binding,
            )
            .field("was_lent", &self.was_lent)
            .field("source_kind", &self.source_kind)
            .field("domains", &self.domains)
            .field("domain_expiries", &self.domain_expiries)
            .field("cookie_count", &self.cookie_count)
            .field("origin_count", &self.origin_count)
            .field("payload_plaintext", &"[redacted]")
            .finish()
    }
}

/// A decrypted Saved identity read from the store.
#[derive(Clone)]
pub struct LoadedSavedIdentity {
    /// Non-secret metadata as exposed by `identity.list`.
    pub info: SavedIdentityInfo,
    /// Identity profile seed.
    pub identity_seed: u64,
    /// Recorded user agent, if any.
    pub user_agent: Option<String>,
    /// Proxy binding, if any.
    pub proxy_binding: Option<SavedProxyBinding>,
    /// `stealth.identity.*` narrowing active when saved, if any.
    pub narrowing: Option<SavedIdentityNarrowing>,
    /// Machine binding, if any.
    pub machine_binding: Option<String>,
    /// The Secret reference that wrapped the identity's data key.
    pub key_reference: String,
    /// Decrypted secret payload bytes (zeroized on drop).
    pub payload_plaintext: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for LoadedSavedIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedSavedIdentity")
            .field("info", &self.info)
            .field("identity_seed", &"[redacted]")
            .field("user_agent", &self.user_agent)
            .field("proxy_bound", &self.proxy_binding.is_some())
            .field("narrowing", &self.narrowing)
            .field("machine_binding", &self.machine_binding)
            .field("key_reference", &self.key_reference)
            .field("payload_plaintext", &"[redacted]")
            .finish()
    }
}

/// A raw encrypted row read from SQLite before unwrapping its data key.
#[derive(Clone)]
pub struct SealedSavedIdentity {
    /// Non-secret metadata.
    pub info: SavedIdentityInfo,
    /// Recorded user agent, if any.
    pub user_agent: Option<String>,
    /// Machine binding, if any.
    pub machine_binding: Option<String>,
    /// The Secret reference that wrapped `wrapped_key`.
    pub key_reference: String,
    wrapped_key: Vec<u8>,
    sealed_payload: Vec<u8>,
    sealed_binding: Vec<u8>,
}

impl fmt::Debug for SealedSavedIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SealedSavedIdentity")
            .field("info", &self.info)
            .field("user_agent", &self.user_agent)
            .field("machine_binding", &self.machine_binding)
            .field("key_reference", &self.key_reference)
            .finish_non_exhaustive()
    }
}

impl SealedSavedIdentity {
    /// Unwraps the identity's data key under `kek`, decrypts its secret
    /// payload and binding, and verifies the authenticated binding against the
    /// row's plaintext metadata columns.
    ///
    /// # Errors
    ///
    /// [`KeyError::DoesNotOpen`] when `kek` does not match, the ciphertext was
    /// moved or tampered with, or plaintext metadata columns disagree with the
    /// authenticated binding.
    pub fn open(self, kek: &SecretString) -> Result<LoadedSavedIdentity, KeyError> {
        let data_key = SAVED_IDENTITY.unwrap(&self.info.name, &self.wrapped_key, kek)?;
        let plaintext = open_identity_payload(&data_key, &self.info.name, &self.sealed_payload)?;
        let binding_bytes =
            open_identity_binding(&data_key, &self.info.name, &self.sealed_binding)?;
        let binding: SealedBinding =
            serde_json::from_slice(&binding_bytes).map_err(|_| KeyError::DoesNotOpen)?;
        if binding.access_mode != self.info.access_mode
            || binding.browser_family != self.info.browser_family
            || binding.user_agent != self.user_agent
            || binding.locale != self.info.locale
            || binding.timezone_id != self.info.timezone_id
            || binding.machine_binding != self.machine_binding
            || binding.was_lent != self.info.was_lent
            || binding.proxy_binding.is_some() != self.info.proxy_bound
        {
            return Err(KeyError::DoesNotOpen);
        }
        Ok(LoadedSavedIdentity {
            info: self.info,
            identity_seed: binding.identity_seed,
            user_agent: self.user_agent,
            proxy_binding: binding.proxy_binding,
            narrowing: binding.narrowing,
            machine_binding: self.machine_binding,
            key_reference: self.key_reference,
            payload_plaintext: plaintext,
        })
    }
}

/// A Saved identity's earliest persistent cookie expiry across its domains,
/// awaiting a one-time `identity_cookie_expiry` Notification (ADR 0056).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookieExpiryEntry {
    /// The Saved identity's unique name within this Product major's store.
    pub name: String,
    /// The normalized cookie domain carrying that earliest expiry.
    pub domain: String,
    /// The earliest persistent cookie expiry across all stored domains.
    pub earliest_expiry: SystemTime,
}

/// Active-use lease keeping a Saved identity pinned while a live Session is
/// using it so neither the background expiry sweep nor on-demand store reads
/// expire or clear the identity's Response cache partition mid-Session
/// (ADR 0035; #1047).
#[derive(Debug)]
pub struct SavedIdentityPin {
    pins: Arc<crate::sync::Mutex<BTreeMap<String, usize>>>,
    name: String,
}

impl Drop for SavedIdentityPin {
    fn drop(&mut self) {
        if let Some(mut pins) = self.pins.lock_on_drop()
            && let Some(count) = pins.get_mut(&self.name)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pins.remove(&self.name);
            }
        }
    }
}

/// The per-user, per-major Saved identity store as one engine opens it.
#[derive(Clone, Debug)]
pub struct SavedIdentityStore {
    store: Arc<KeptStore<IdentityStoreFile>>,
    changed: Arc<watch::Sender<u64>>,
    owner: Arc<TaskOwner>,
    response_cache: Option<(ResponseCache, String)>,
    active_pins: Arc<crate::sync::Mutex<BTreeMap<String, usize>>>,
}

impl SavedIdentityStore {
    /// Creates a handle to the per-major Saved identity store at `path` with
    /// install-wide writer lock `lock_path`. Nothing is created on disk until
    /// the first write.
    pub fn of(
        path: PathBuf,
        lock_path: PathBuf,
        engine: &ProductVersion,
        vfs: Option<String>,
        owner: Arc<TaskOwner>,
    ) -> Self {
        let file = IdentityStoreFile {
            path,
            lock_path,
            opener: SqliteOpener::new(Opener::new(&SAVED_IDENTITY_STORE, engine.major_minor())),
            vfs,
            settings: None,
        };
        Self {
            store: Arc::new(KeptStore::of(
                file,
                "saved-identities-writer",
                Arc::clone(&owner),
            )),
            changed: Arc::new(watch::Sender::new(0)),
            owner,
            response_cache: None,
            active_pins: Arc::new(crate::sync::Mutex::new(BTreeMap::new())),
        }
    }

    /// Acquires an active-use pin for Saved identity `name` until the returned
    /// [`SavedIdentityPin`] drops. Pinned identities are never pruned for
    /// inactivity.
    #[must_use]
    pub fn pin(&self, name: &str) -> SavedIdentityPin {
        pin_name(&self.active_pins, name)
    }

    /// Names of Saved identities currently pinned by live Sessions.
    fn pinned_names(&self) -> BTreeSet<String> {
        snapshot_pinned(&self.active_pins)
    }

    /// Updates `last_used_at = now` for Saved identity `name` if the store and
    /// row still exist (without creating `saved-identities.sqlite` when absent).
    /// Called when an active Session using `name` closes so its inactivity
    /// clock starts when the Session finishes rather than when it opened.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, or format failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once the write is queued: dropping the future may still
    /// commit the updated `last_used_at`.
    pub async fn touch_last_used(&self, name: String, now: SystemTime) -> Result<(), StoreError> {
        if !self.exists(&name).await? {
            return Ok(());
        }
        self.store
            .write(Some(()), move |file, connection| {
                let _lock = file.lock_exclusive()?;
                file.in_transaction(connection, Transaction::Write, |connection| {
                    connection
                        .prepare_cached(
                            "UPDATE saved_identities SET last_used_at = ?2 WHERE name = ?1",
                        )?
                        .execute(params![name.as_str(), StoredTime(now)])?;
                    Ok(())
                })?;
                file.restrict_permissions();
                Ok(())
            })
            .await
    }

    /// Attaches the engine's settings so SQLite busy timeouts derive from
    /// `timeout.hello` (ADR 0059).
    #[must_use]
    pub(crate) fn with_settings(mut self, settings: crate::settings::Settings) -> Self {
        if let Some(store) = Arc::get_mut(&mut self.store)
            && let Some(file) = store.file_mut()
        {
            file.settings = Some(settings);
        }
        self
    }

    /// Attaches the Response cache of the same major and the owning `person`
    /// so deleting or expiring a Saved identity clears its cache partition
    /// (ADR 0046).
    #[must_use]
    pub fn with_response_cache(
        mut self,
        response_cache: ResponseCache,
        person: impl Into<String>,
    ) -> Self {
        self.response_cache = Some((response_cache, person.into()));
        self
    }

    /// Clears the Response cache partition owned by the deleted Saved identity
    /// `name`, if a Response cache is attached (ADR 0046). Reserved names that
    /// never own a Saved identity partition (`public`, `session:*`) are
    /// ignored; a cache of a format version this engine cannot read keeps its
    /// entries with a warning.
    async fn clear_cache_partition(&self, name: &str) -> Result<(), StoreError> {
        let Some((cache, person)) = &self.response_cache else {
            return Ok(());
        };
        cache
            .forget_saved_identity(name, Some(person))
            .await
            .map_err(|source| StoreError::ResponseCache {
                name: name.to_owned(),
                source,
            })
    }

    /// Subscribes to store mutations (save, delete, prune) so background
    /// monitors such as the Daemon's cookie-expiry timer can reschedule
    /// immediately (ADR 0056).
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn notify_changed(&self) {
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    /// Reads an import source file on the engine's blocking pool up to
    /// `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns an error description if the file cannot be read or exceeds
    /// `max_bytes`.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future discards the read result without
    /// modifying any store state; the blocking read runs to completion.
    pub async fn read_file_capped(&self, path: String, max_bytes: u64) -> Result<Vec<u8>, String> {
        self.owner
            .blocking(move || read_file_capped_blocking(Path::new(&path), max_bytes))
            .await
    }

    /// Whether a call found the store's `lowest_minor` raised past this engine.
    pub fn locked_out(&self) -> watch::Receiver<bool> {
        self.store.file().opener.locked_out()
    }

    /// Encrypts `new_identity` under a fresh per-identity data key wrapped by
    /// `kek` (from `key_reference`), acquires the install-wide writer lock,
    /// replaces any existing identity of the same name, and returns its
    /// [`SavedIdentityInfo`].
    ///
    /// # Errors
    ///
    /// [`StoreError`] if encryption, locking, format verification, or SQLite fails.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once queued on the writer: dropping the future may still
    /// commit the upsert in SQLite, leaving the store consistent either way.
    pub async fn save(
        &self,
        mut new_identity: NewSavedIdentity,
        key_reference: String,
        kek: SecretString,
        now: SystemTime,
        max_unused_age: Option<Duration>,
    ) -> Result<SavedIdentityInfo, StoreError> {
        let mut data_key = Zeroizing::new([0_u8; KEY_LENGTH]);
        getrandom::fill(data_key.as_mut_slice()).map_err(KeyError::NoRandomness)?;
        let wrapped_key = SAVED_IDENTITY.wrap(&data_key, &new_identity.name, &kek)?;
        let sealed_payload = seal_identity_payload(
            &data_key,
            &new_identity.name,
            &new_identity.payload_plaintext,
        )?;
        let proxy_bound = new_identity.proxy_binding.is_some();
        let domains: Vec<String> = std::mem::take(&mut new_identity.domains)
            .into_iter()
            .collect();
        let domains_json =
            serde_json::to_string(&domains).map_err(|error| StoreError::Corrupt {
                name: new_identity.name.clone(),
                message: error.to_string(),
            })?;
        let domain_expiries = std::mem::take(&mut new_identity.domain_expiries);
        let domain_expiries_json =
            serde_json::to_string(&domain_expiries).map_err(|error| StoreError::Corrupt {
                name: new_identity.name.clone(),
                message: error.to_string(),
            })?;
        let cookie_count_i64 = i64::try_from(new_identity.cookie_count).unwrap_or(i64::MAX);
        let origin_count_i64 = i64::try_from(new_identity.origin_count).unwrap_or(i64::MAX);

        let prepared = PreparedSave {
            new_identity,
            key_reference,
            data_key,
            wrapped_key,
            sealed_payload,
            domains,
            domains_json,
            domain_expiries,
            domain_expiries_json,
            proxy_bound,
            cookie_count_i64,
            origin_count_i64,
            now,
            max_unused_age,
        };
        let info = self
            .store
            .write(None, move |file, connection| {
                let _lock = file.lock_exclusive()?;
                let result =
                    file.in_fallible_transaction(connection, Transaction::Write, |connection| {
                        upsert_row(connection, prepared)
                    });
                file.restrict_permissions();
                result
            })
            .await?;
        self.notify_changed();
        Ok(info)
    }

    /// Prunes any identities unused for at least `max_unused_age` at `now` and
    /// returns the names that expired (for Audit logging). If the store file
    /// does not exist yet, returns empty without creating it.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, or format failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once the delete transaction is queued: dropping the
    /// future may still delete expired rows without returning their names, and
    /// dropping it after the delete commits may leave expired identities'
    /// Response cache partitions un-cleared.
    pub async fn prune_expired(
        &self,
        now: SystemTime,
        max_unused_age: Option<Duration>,
    ) -> Result<Vec<String>, StoreError> {
        let Some(max_age) = max_unused_age else {
            return Ok(Vec::new());
        };
        let pinned_read = self.pinned_names();
        let expired = self
            .store
            .read(Some(Vec::new()), move |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    find_expired_names(connection, now, max_age, &pinned_read)
                })
            })
            .await?;
        if expired.is_empty() {
            return Ok(Vec::new());
        }
        let active_pins = Arc::clone(&self.active_pins);
        let deleted = self
            .store
            .write(Some(Vec::new()), move |file, connection| {
                let _lock = file.lock_exclusive()?;
                let deleted =
                    file.in_transaction(connection, Transaction::Write, |connection| {
                        let pinned = snapshot_pinned(&active_pins);
                        let names = find_expired_names(connection, now, max_age, &pinned)?;
                        let mut stmt = connection
                            .prepare_cached("DELETE FROM saved_identities WHERE name = ?1")?;
                        let mut notif_stmt = connection.prepare_cached(
                            "DELETE FROM cookie_expiry_notifications WHERE name = ?1",
                        )?;
                        for name in &names {
                            stmt.execute([name.as_str()])?;
                            notif_stmt.execute([name.as_str()])?;
                        }
                        Ok(names)
                    })?;
                file.restrict_permissions();
                Ok(deleted)
            })
            .await?;
        if !deleted.is_empty() {
            self.notify_changed();
            for name in &deleted {
                if let Err(error) = self.clear_cache_partition(name).await {
                    tracing::warn!(
                        saved_identity = %name,
                        %error,
                        "the expired Saved identity's Response cache partition was not cleared"
                    );
                }
            }
        }
        Ok(deleted)
    }

    /// Lists all non-expired Saved identities (metadata only, never decrypting
    /// secret payloads), pruning expired entries first and returning
    /// `(identities, expired_names)`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, format, or metadata failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe during the initial [`Self::prune_expired`] step; once
    /// pruning finishes, dropping the future discards only the read query.
    pub async fn list(
        &self,
        now: SystemTime,
        max_unused_age: Option<Duration>,
    ) -> Result<(Vec<SavedIdentityInfo>, Vec<String>), StoreError> {
        let expired = self.prune_expired(now, max_unused_age).await?;
        let rows = self
            .store
            .read(Some(Vec::new()), move |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    let mut stmt = connection.prepare_cached(&format!(
                        "SELECT {COLUMNS} FROM saved_identities ORDER BY name"
                    ))?;
                    let mapped = stmt.query_map([], |row| decode_sealed(row, max_unused_age))?;
                    let mut out = Vec::new();
                    for item in mapped {
                        out.push(item?.info);
                    }
                    Ok(out)
                })
            })
            .await?;
        Ok((rows, expired))
    }

    /// Loads the encrypted row for `name` after pruning expired entries. When
    /// `touch_last_used` is `true`, updates `last_used_at = now` under the
    /// install-wide lock so reusing an identity resets its 30-day inactivity
    /// window. Returns `(Option<SealedSavedIdentity>, expired_names)`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, format, or metadata failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe during [`Self::prune_expired`] or when
    /// `touch_last_used` is `true`: dropping the future may still commit the
    /// pruning or `last_used_at` update.
    pub async fn load_sealed(
        &self,
        name: String,
        now: SystemTime,
        max_unused_age: Option<Duration>,
        touch_last_used: bool,
    ) -> Result<(Option<SealedSavedIdentity>, Vec<String>), StoreError> {
        let expired = self.prune_expired(now, max_unused_age).await?;
        if !touch_last_used {
            let loaded = self
                .store
                .read(Some(None), move |file, connection| {
                    file.in_transaction(connection, Transaction::Read, |connection| {
                        let mut stmt = connection.prepare_cached(&format!(
                            "SELECT {COLUMNS} FROM saved_identities WHERE name = ?1"
                        ))?;
                        stmt.query_row([name.as_str()], |row| decode_sealed(row, max_unused_age))
                            .optional()
                    })
                })
                .await?;
            return Ok((loaded, expired));
        }
        // Check existence first on the read connection so missing names do not
        // create an empty store file.
        if !self.exists(&name).await? {
            return Ok((None, expired));
        }
        let loaded = self
            .touch_and_load(name, now, max_unused_age, |sealed, _| sealed)
            .await?;
        Ok((loaded, expired))
    }

    /// Loads the encrypted row for `name` for Session reuse: prunes unpinned
    /// expired entries first (so an already-expired `name` is never
    /// resurrected), updates `last_used_at = now`, and atomically acquires an
    /// active-use [`SavedIdentityPin`] under the store's writer lock so a
    /// concurrent expiry sweep cannot delete `name` or clear its Response cache
    /// partition while the Session is open (ADR 0035; #1047).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, format, or metadata failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe during [`Self::prune_expired`] or the `last_used_at`
    /// update: dropping the future may still commit pruning or the timestamp
    /// refresh (the returned pin drops cleanly if the future is dropped).
    pub async fn load_sealed_for_session(
        &self,
        name: String,
        now: SystemTime,
        max_unused_age: Option<Duration>,
    ) -> Result<(Option<(SealedSavedIdentity, SavedIdentityPin)>, Vec<String>), StoreError> {
        let expired = self.prune_expired(now, max_unused_age).await?;
        if !self.exists(&name).await? {
            return Ok((None, expired));
        }
        let active_pins = Arc::clone(&self.active_pins);
        let loaded = self
            .touch_and_load(name, now, max_unused_age, move |sealed, name| {
                let pin = pin_name(&active_pins, name);
                (sealed, pin)
            })
            .await?;
        Ok((loaded, expired))
    }

    async fn touch_and_load<T, F>(
        &self,
        name: String,
        now: SystemTime,
        max_unused_age: Option<Duration>,
        map_loaded: F,
    ) -> Result<Option<T>, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(SealedSavedIdentity, &str) -> T + Send + 'static,
    {
        self.store
            .write(Some(None), move |file, connection| {
                let _lock = file.lock_exclusive()?;
                let loaded = file.in_transaction(connection, Transaction::Write, |connection| {
                    let updated = connection
                        .prepare_cached(
                            "UPDATE saved_identities SET last_used_at = ?2 WHERE name = ?1",
                        )?
                        .execute(params![name.as_str(), StoredTime(now)])?;
                    if updated == 0 {
                        return Ok(None);
                    }
                    let mut stmt = connection.prepare_cached(&format!(
                        "SELECT {COLUMNS} FROM saved_identities WHERE name = ?1"
                    ))?;
                    let sealed = stmt
                        .query_row([name.as_str()], |row| decode_sealed(row, max_unused_age))
                        .optional()?;
                    Ok(sealed.map(|row| map_loaded(row, &name)))
                })?;
                file.restrict_permissions();
                Ok(loaded)
            })
            .await
    }

    async fn exists(&self, name: &str) -> Result<bool, StoreError> {
        let name = name.to_owned();
        self.store
            .read(Some(false), move |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    let found: Option<i64> = connection
                        .prepare_cached("SELECT 1 FROM saved_identities WHERE name = ?1")?
                        .query_row([name.as_str()], |row| row.get(0))
                        .optional()?;
                    Ok(found.is_some())
                })
            })
            .await
    }

    /// Deletes the Saved identity `name` under the install-wide lock. Returns
    /// `true` if a row existed and was deleted. If the store does not exist
    /// yet, returns `false` without creating it.
    ///
    /// Clears the identity's Response cache partition before committing the
    /// SQLite deletion so a Response cache failure leaves the identity row in
    /// place and retryable via `identity.delete` (without skipping deletion
    /// audit logging once the delete succeeds).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, format, or Response cache failure
    /// ([`StoreError::ResponseCache`] leaves the identity row intact so
    /// retrying `identity.delete` retries cache clearing).
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once cache clearing or the SQLite delete is queued on
    /// its writer: dropping the future may clear the cache partition or delete
    /// the row without returning whether it existed.
    pub async fn delete(&self, name: String) -> Result<bool, StoreError> {
        if !self.exists(&name).await? {
            return Ok(false);
        }
        self.clear_cache_partition(&name).await?;
        let deleted = self
            .store
            .write(None, move |file, connection| {
                let _lock = file.lock_exclusive()?;
                let deleted =
                    file.in_transaction(connection, Transaction::Write, |connection| {
                        let count = connection
                            .prepare_cached("DELETE FROM saved_identities WHERE name = ?1")?
                            .execute([name.as_str()])?;
                        connection
                            .prepare_cached(
                                "DELETE FROM cookie_expiry_notifications WHERE name = ?1",
                            )?
                            .execute([name.as_str()])?;
                        Ok(count > 0)
                    })?;
                file.restrict_permissions();
                Ok(deleted)
            })
            .await?;
        if deleted {
            self.notify_changed();
        }
        Ok(deleted)
    }

    /// All active Saved identities whose cookies have a recorded expiry,
    /// including ones already notified by a Daemon (ADR 0056: Attached engines
    /// warn at run start regardless of Daemon notification state). Returns
    /// empty without creating the store file when none exists yet.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, format, or metadata failure.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future discards only the read query.
    pub async fn cookie_expiries(
        &self,
        now: SystemTime,
        max_unused_age: Option<Duration>,
    ) -> Result<Vec<CookieExpiryEntry>, StoreError> {
        self.read_cookie_expiries(now, max_unused_age, false).await
    }

    /// All active Saved identities whose cookies have a recorded expiry and
    /// whose cookie expiry has not yet been recorded as notified (ADR 0056).
    /// Returns empty without creating the store file when none exists yet.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, format, or metadata failure.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future discards only the read query.
    pub async fn pending_cookie_expiries(
        &self,
        now: SystemTime,
        max_unused_age: Option<Duration>,
    ) -> Result<Vec<CookieExpiryEntry>, StoreError> {
        self.read_cookie_expiries(now, max_unused_age, true).await
    }

    async fn read_cookie_expiries(
        &self,
        now: SystemTime,
        max_unused_age: Option<Duration>,
        exclude_notified: bool,
    ) -> Result<Vec<CookieExpiryEntry>, StoreError> {
        let pinned = self.pinned_names();
        self.store
            .read(Some(Vec::new()), move |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    let notified = if exclude_notified
                        && sqlite_store::has_table(connection, "cookie_expiry_notifications")?
                    {
                        connection
                            .prepare_cached(
                                "SELECT name, earliest_expiry FROM cookie_expiry_notifications",
                            )?
                            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                            .collect::<rusqlite::Result<BTreeMap<String, StoredTime>>>()?
                    } else {
                        BTreeMap::new()
                    };
                    let mut stmt = connection.prepare_cached(
                        "SELECT name, domain_expiries, last_used_at FROM saved_identities ORDER BY name",
                    )?;
                    let rows = stmt.query_map([], |row| {
                        let name: String = row.get(0)?;
                        let domain_expiries_json: String = row.get(1)?;
                        let domain_expiries: Vec<DomainCookieExpiry> =
                            serde_json::from_str(&domain_expiries_json).map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    1,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })?;
                        let last_used_at = row.get::<_, StoredTime>(2)?.0;
                        Ok((name, domain_expiries, last_used_at))
                    })?;
                    let mut entries = Vec::new();
                    for item in rows {
                        let (name, domain_expiries, last_used_at) = item?;
                        if !pinned.contains(&name)
                            && let Some(max_age) = max_unused_age
                            && now
                                .duration_since(last_used_at)
                                .is_ok_and(|elapsed| elapsed >= max_age)
                        {
                            continue;
                        }
                        let Some(earliest) = earliest_domain_expiry(&domain_expiries) else {
                            continue;
                        };
                        if notified
                            .get(&name)
                            .is_some_and(|sent| same_stored_time(*sent, earliest.earliest_expiry))
                        {
                            continue;
                        }
                        entries.push(CookieExpiryEntry {
                            name,
                            domain: earliest.domain.clone(),
                            earliest_expiry: earliest.earliest_expiry,
                        });
                    }
                    Ok(entries)
                })
            })
            .await
    }

    /// Snapshots every stored Saved identity row (still sealed with its
    /// wrapped data key) for a Group backup (ADR 0055).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, format, or serialization failure.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future only discards the read query.
    pub(crate) async fn snapshot_for_backup(&self) -> Result<Vec<BackupSavedIdentity>, StoreError> {
        let rows = self
            .store
            .read(Some(Vec::new()), |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    let mut stmt = connection.prepare_cached(&format!(
                        "SELECT {COLUMNS} FROM saved_identities ORDER BY name"
                    ))?;
                    let mapped = stmt.query_map([], read_raw_row)?;
                    let mut out = Vec::new();
                    for item in mapped {
                        out.push(item?);
                    }
                    Ok(out)
                })
            })
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for raw in rows {
            let encoded = encode_raw_row(&raw)?;
            out.push(BackupSavedIdentity {
                name: raw.name,
                sealed_record_base64: encoded,
            });
        }
        Ok(out)
    }

    /// Exports one sealed Saved identity row as base64-encoded JSON for
    /// Group member write-back retention until a covering Group backup is
    /// announced (ADR 0055).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, format, or serialization failure.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future only discards the read query.
    pub(crate) async fn export_sealed_row(
        &self,
        name: String,
    ) -> Result<Option<String>, StoreError> {
        let raw = self
            .store
            .read(Some(None), move |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    connection
                        .prepare_cached(&format!(
                            "SELECT {COLUMNS} FROM saved_identities WHERE name = ?1"
                        ))?
                        .query_row([name.as_str()], read_raw_row)
                        .optional()
                })
            })
            .await?;
        raw.as_ref().map(encode_raw_row).transpose()
    }

    /// Restores sealed Saved identity rows from a Group backup or re-reported
    /// Group member write-backs without decrypting their secret payloads
    /// (ADR 0055).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, format, or decoding failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe: dropping the future may still commit the write.
    pub(crate) async fn restore_from_backup(
        &self,
        records: &[BackupSavedIdentity],
    ) -> Result<(), StoreError> {
        if records.is_empty() {
            return Ok(());
        }
        let decoded = decode_backup_rows(records)?;
        self.store
            .write(None, move |file, connection| {
                let _lock = file.lock_exclusive()?;
                file.in_transaction(connection, Transaction::Write, |connection| {
                    let mut stmt = connection.prepare_cached(UPSERT_SQL)?;
                    for DecodedBackupRow {
                        raw,
                        wrapped_key,
                        sealed_payload,
                        sealed_binding,
                    } in &decoded
                    {
                        stmt.execute(params![
                            raw.name.as_str(),
                            raw.access_mode.as_str(),
                            raw.browser_family.as_str(),
                            raw.user_agent.as_deref(),
                            raw.locale.as_deref(),
                            raw.timezone_id.as_deref(),
                            raw.proxy_bound,
                            raw.machine_binding.as_deref(),
                            raw.was_lent,
                            raw.source_kind.as_deref(),
                            raw.domains.as_str(),
                            raw.domain_expiries.as_str(),
                            raw.cookie_count,
                            raw.origin_count,
                            raw.created_at.as_str(),
                            raw.updated_at.as_str(),
                            raw.last_used_at.as_str(),
                            wrapped_key.as_slice(),
                            raw.key_reference.as_str(),
                            sealed_payload.as_slice(),
                            sealed_binding.as_slice(),
                        ])?;
                    }
                    Ok(())
                })?;
                file.restrict_permissions();
                Ok(())
            })
            .await?;
        self.notify_changed();
        Ok(())
    }

    /// Records that `identity_cookie_expiry` was sent for Saved identity `name`
    /// at `earliest_expiry`, preventing duplicate Notifications across runs and
    /// Daemon restarts until the identity is re-saved with a different earliest
    /// expiry (ADR 0056). Returns `true` if newly recorded, `false` if already
    /// recorded or if the identity no longer exists.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, or format failure.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once queued on the writer: dropping the future may still
    /// commit the notification record.
    pub async fn mark_cookie_expiry_notified(
        &self,
        name: String,
        earliest_expiry: SystemTime,
        sent_at: SystemTime,
    ) -> Result<bool, StoreError> {
        if !self.exists(&name).await? {
            return Ok(false);
        }
        self.store
            .write(None, move |file, connection| {
                let _lock = file.lock_exclusive()?;
                let recorded = file.in_transaction(connection, Transaction::Write, |connection| {
                    let exists: Option<i64> = connection
                        .prepare_cached("SELECT 1 FROM saved_identities WHERE name = ?1")?
                        .query_row([name.as_str()], |row| row.get(0))
                        .optional()?;
                    if exists.is_none() {
                        return Ok(false);
                    }
                    let existing: Option<StoredTime> = connection
                        .prepare_cached(
                            "SELECT earliest_expiry FROM cookie_expiry_notifications WHERE name = ?1",
                        )?
                        .query_row([name.as_str()], |row| row.get(0))
                        .optional()?;
                    if existing.is_some_and(|sent| same_stored_time(sent, earliest_expiry)) {
                        return Ok(false);
                    }
                    connection
                        .prepare_cached(
                            "INSERT INTO cookie_expiry_notifications (name, earliest_expiry, sent_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT (name) DO UPDATE SET
                                 earliest_expiry = excluded.earliest_expiry,
                                 sent_at = excluded.sent_at",
                        )?
                        .execute(params![
                            name.as_str(),
                            StoredTime(earliest_expiry),
                            StoredTime(sent_at),
                        ])?;
                    Ok(true)
                })?;
                file.restrict_permissions();
                Ok(recorded)
            })
            .await
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RawSavedIdentityRow {
    name: String,
    access_mode: String,
    browser_family: String,
    user_agent: Option<String>,
    locale: Option<String>,
    timezone_id: Option<String>,
    proxy_bound: i64,
    machine_binding: Option<String>,
    was_lent: i64,
    source_kind: Option<String>,
    domains: String,
    domain_expiries: String,
    cookie_count: i64,
    origin_count: i64,
    created_at: String,
    updated_at: String,
    last_used_at: String,
    wrapped_key_base64: String,
    key_reference: String,
    sealed_payload_base64: String,
    sealed_binding_base64: String,
}

fn read_raw_row(row: &Row<'_>) -> rusqlite::Result<RawSavedIdentityRow> {
    let wrapped_key: Vec<u8> = row.get(17)?;
    let sealed_payload: Vec<u8> = row.get(19)?;
    let sealed_binding: Vec<u8> = row.get(20)?;
    Ok(RawSavedIdentityRow {
        name: row.get(0)?,
        access_mode: row.get(1)?,
        browser_family: row.get(2)?,
        user_agent: row.get(3)?,
        locale: row.get(4)?,
        timezone_id: row.get(5)?,
        proxy_bound: row.get(6)?,
        machine_binding: row.get(7)?,
        was_lent: row.get(8)?,
        source_kind: row.get(9)?,
        domains: row.get(10)?,
        domain_expiries: row.get(11)?,
        cookie_count: row.get(12)?,
        origin_count: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        last_used_at: row.get(16)?,
        wrapped_key_base64: BASE64.encode(&wrapped_key),
        key_reference: row.get(18)?,
        sealed_payload_base64: BASE64.encode(&sealed_payload),
        sealed_binding_base64: BASE64.encode(&sealed_binding),
    })
}

fn encode_raw_row(raw: &RawSavedIdentityRow) -> Result<String, StoreError> {
    let bytes = serde_json::to_vec(raw).map_err(|error| StoreError::Corrupt {
        name: raw.name.clone(),
        message: format!("failed to serialize backup saved identity: {error}"),
    })?;
    Ok(BASE64.encode(&bytes))
}

fn earliest_domain_expiry(expiries: &[DomainCookieExpiry]) -> Option<&DomainCookieExpiry> {
    expiries.iter().min_by(|left, right| {
        left.earliest_expiry
            .cmp(&right.earliest_expiry)
            .then_with(|| left.domain.cmp(&right.domain))
    })
}

fn same_stored_time(stored: StoredTime, candidate: SystemTime) -> bool {
    goodfetch_protocol::point_in_time::to_rfc3339(stored.0).ok()
        == goodfetch_protocol::point_in_time::to_rfc3339(candidate).ok()
}

fn pin_name(
    pins: &Arc<crate::sync::Mutex<BTreeMap<String, usize>>>,
    name: &str,
) -> SavedIdentityPin {
    *pins.lock().entry(name.to_owned()).or_insert(0) += 1;
    SavedIdentityPin {
        pins: Arc::clone(pins),
        name: name.to_owned(),
    }
}

fn snapshot_pinned(pins: &crate::sync::Mutex<BTreeMap<String, usize>>) -> BTreeSet<String> {
    pins.lock()
        .iter()
        .filter(|(_, count)| **count > 0)
        .map(|(name, _)| name.clone())
        .collect()
}

fn find_expired_names(
    connection: &Connection,
    now: SystemTime,
    max_age: Duration,
    pinned: &BTreeSet<String>,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = connection
        .prepare_cached("SELECT name, last_used_at FROM saved_identities ORDER BY name")?;
    let rows = stmt.query_map([], |row| {
        let name: String = row.get(0)?;
        let last_used: StoredTime = row.get(1)?;
        Ok((name, last_used.0))
    })?;
    let mut expired = Vec::new();
    for item in rows {
        let (name, last_used) = item?;
        if pinned.contains(&name) {
            continue;
        }
        if now
            .duration_since(last_used)
            .is_ok_and(|elapsed| elapsed >= max_age)
        {
            expired.push(name);
        }
    }
    Ok(expired)
}

fn decode_sealed(
    row: &Row<'_>,
    max_unused_age: Option<Duration>,
) -> rusqlite::Result<SealedSavedIdentity> {
    let name: String = row.get(0)?;
    let access_mode: String = row.get(1)?;
    let browser_family: String = row.get(2)?;
    let user_agent: Option<String> = row.get(3)?;
    let locale: Option<String> = row.get(4)?;
    let timezone_id: Option<String> = row.get(5)?;
    let proxy_bound = row.get::<_, i64>(6)? != 0;
    let machine_binding: Option<String> = row.get(7)?;
    let was_lent = row.get::<_, i64>(8)? != 0;
    let source_kind: Option<String> = row.get(9)?;
    let domains_json: String = row.get(10)?;
    let domains: Vec<String> = serde_json::from_str(&domains_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let domain_expiries_json: String = row.get(11)?;
    let domain_expiries: Vec<DomainCookieExpiry> = serde_json::from_str(&domain_expiries_json)
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    let cookie_count = u64::try_from(row.get::<_, i64>(12)?).unwrap_or(0);
    let origin_count = u64::try_from(row.get::<_, i64>(13)?).unwrap_or(0);
    let created_at = row.get::<_, StoredTime>(14)?.0;
    let updated_at = row.get::<_, StoredTime>(15)?.0;
    let last_used_at = row.get::<_, StoredTime>(16)?.0;
    let wrapped_key: Vec<u8> = row.get(17)?;
    let key_reference: String = row.get(18)?;
    let sealed_payload: Vec<u8> = row.get(19)?;
    let sealed_binding: Vec<u8> = row.get(20)?;
    let expires_at = max_unused_age.and_then(|age| last_used_at.checked_add(age));

    Ok(SealedSavedIdentity {
        info: SavedIdentityInfo {
            name,
            access_mode,
            browser_family,
            locale,
            timezone_id,
            domains,
            domain_expiries,
            cookie_count,
            origin_count,
            was_lent,
            machine_bound: machine_binding.is_some(),
            proxy_bound,
            source_kind,
            created_at,
            updated_at,
            last_used_at,
            expires_at,
            warnings: Vec::new(),
        },
        user_agent,
        machine_binding,
        key_reference,
        wrapped_key,
        sealed_payload,
        sealed_binding,
    })
}

#[derive(Debug)]
struct IdentityStoreFile {
    path: PathBuf,
    lock_path: PathBuf,
    opener: SqliteOpener,
    vfs: Option<String>,
    settings: Option<crate::settings::Settings>,
}

enum Failure {
    Sqlite(rusqlite::Error),
    Refused(Refusal),
    Store(StoreError),
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
impl IdentityStoreFile {
    fn busy_timeout(&self) -> Duration {
        self.settings.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().store_busy,
            |settings| settings.waits_now().store_busy,
        )
    }

    fn failed(&self, error: &impl std::fmt::Display) -> StoreError {
        StoreError::State(RunStateError::Sqlite {
            path: self.path.clone(),
            message: error.to_string(),
        })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "install-wide writer lock runs exclusively on the store's blocking writer thread"
    )]
    fn lock_exclusive(&self) -> Result<std::fs::File, StoreError> {
        if let Some(folder) = self.lock_path.parent() {
            std::fs::create_dir_all(folder).map_err(|error| StoreError::Lock {
                path: self.lock_path.clone(),
                message: error.to_string(),
            })?;
        }
        let file = open_private_lock(&self.lock_path).map_err(|error| StoreError::Lock {
            path: self.lock_path.clone(),
            message: error.to_string(),
        })?;
        file.lock().map_err(|error| StoreError::Lock {
            path: self.lock_path.clone(),
            message: error.to_string(),
        })?;
        Ok(file)
    }

    /// Sets mode `0600` on Unix on the SQLite store and its `-wal`/`-shm`
    /// companions so no other OS user can read the encrypted store (ADR 0035).
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unused_self,
            reason = "only Unix sets file modes; other OSes keep the same call shape"
        )
    )]
    fn restrict_permissions(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let base = self.path.as_os_str();
            let mut wal = base.to_os_string();
            wal.push("-wal");
            let mut shm = base.to_os_string();
            shm.push("-shm");
            for candidate in [self.path.as_path(), Path::new(&wal), Path::new(&shm)] {
                let _ = std::fs::set_permissions(candidate, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    fn in_transaction<T>(
        &self,
        connection: &Connection,
        mode: Transaction,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        self.in_fallible_transaction(connection, mode, |connection| {
            work(connection).map_err(Failure::Sqlite)
        })
    }

    fn in_fallible_transaction<T>(
        &self,
        connection: &Connection,
        mode: Transaction,
        work: impl FnOnce(&Connection) -> Result<T, Failure>,
    ) -> Result<T, StoreError> {
        self.opener
            .try_transaction(connection, mode, work)
            .map_err(|failure| match failure {
                Failure::Sqlite(error) => self.failed(&error),
                Failure::Refused(refusal) => RunStateError::refused(refusal).into(),
                Failure::Store(error) => error,
            })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the store's blocking writer thread"
)]
fn open_private_lock(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

impl StoreFile for IdentityStoreFile {
    type Error = StoreError;

    fn path(&self) -> &Path {
        &self.path
    }

    fn exists(&self) -> bool {
        match self.vfs.as_deref() {
            None => self.path.exists(),
            Some(vfs) => !matches!(
                File::new(&self.path, Some(vfs)).connect_existing(Access::ReadOnly),
                Ok(None)
            ),
        }
    }

    fn open(&self) -> Result<Connection, StoreError> {
        let connection = File::new(&self.path, self.vfs.as_deref())
            .open(&Opening {
                folder: Folder::Make,
                access: Access::Create,
                wait: Wait::Busy(self.busy_timeout()),
                durability: Durability::SYNCED,
                counting: None,
                schema: None,
            })
            .map_err(|error| self.failed(&error))?;
        connection
            .pragma_update(None, "secure_delete", "ON")
            .map_err(|error| self.failed(&error))?;
        for statement in SCHEMA {
            sqlite_store::run_cached(&connection, statement)
                .map_err(|error| self.failed(&error))?;
        }
        self.opener
            .initialize(&connection)
            .map_err(|error| self.failed(&error))?;
        self.restrict_permissions();
        Ok(connection)
    }

    fn open_read(&self) -> Result<Connection, StoreError> {
        let connection = File::new(&self.path, self.vfs.as_deref())
            .connect(Access::ReadOnly)
            .map_err(|error| self.failed(&error))?;
        connection
            .busy_timeout(self.busy_timeout())
            .map_err(|error| self.failed(&error))?;
        Ok(connection)
    }

    fn stopped(&self, stopped: &ActorStopped) -> StoreError {
        self.failed(stopped)
    }
}

struct PreparedSave {
    new_identity: NewSavedIdentity,
    key_reference: String,
    data_key: Zeroizing<[u8; KEY_LENGTH]>,
    wrapped_key: Vec<u8>,
    sealed_payload: Vec<u8>,
    domains: Vec<String>,
    domains_json: String,
    domain_expiries: Vec<DomainCookieExpiry>,
    domain_expiries_json: String,
    proxy_bound: bool,
    cookie_count_i64: i64,
    origin_count_i64: i64,
    now: SystemTime,
    max_unused_age: Option<Duration>,
}

struct DecodedBackupRow {
    raw: RawSavedIdentityRow,
    wrapped_key: Vec<u8>,
    sealed_payload: Vec<u8>,
    sealed_binding: Vec<u8>,
}

fn decode_backup_rows(
    records: &[BackupSavedIdentity],
) -> Result<Vec<DecodedBackupRow>, StoreError> {
    let mut decoded = Vec::with_capacity(records.len());
    for record in records {
        let bytes = BASE64
            .decode(record.sealed_record_base64.as_bytes())
            .map_err(|error| StoreError::Corrupt {
                name: record.name.clone(),
                message: format!("invalid base64 in backup saved identity: {error}"),
            })?;
        let raw: RawSavedIdentityRow =
            serde_json::from_slice(&bytes).map_err(|error| StoreError::Corrupt {
                name: record.name.clone(),
                message: format!("invalid JSON in backup saved identity: {error}"),
            })?;
        if raw.name != record.name {
            return Err(StoreError::Corrupt {
                name: record.name.clone(),
                message: format!(
                    "backup saved identity name `{}` does not match sealed row name `{}`",
                    record.name, raw.name
                ),
            });
        }
        let wrapped_key = BASE64
            .decode(raw.wrapped_key_base64.as_bytes())
            .map_err(|error| StoreError::Corrupt {
                name: record.name.clone(),
                message: format!("invalid wrapped_key base64: {error}"),
            })?;
        let sealed_payload = BASE64
            .decode(raw.sealed_payload_base64.as_bytes())
            .map_err(|error| StoreError::Corrupt {
                name: record.name.clone(),
                message: format!("invalid sealed_payload base64: {error}"),
            })?;
        let sealed_binding = BASE64
            .decode(raw.sealed_binding_base64.as_bytes())
            .map_err(|error| StoreError::Corrupt {
                name: record.name.clone(),
                message: format!("invalid sealed_binding base64: {error}"),
            })?;
        decoded.push(DecodedBackupRow {
            raw,
            wrapped_key,
            sealed_payload,
            sealed_binding,
        });
    }
    Ok(decoded)
}

/// Validates sealed Saved identity records from a Group backup before any
/// Lead Daemon store is mutated during promotion (ADR 0055).
pub(crate) fn validate_backup_records(records: &[BackupSavedIdentity]) -> Result<(), StoreError> {
    let _ = decode_backup_rows(records)?;
    Ok(())
}

const UPSERT_SQL: &str = "INSERT INTO saved_identities (
    name, access_mode, browser_family, user_agent, locale, timezone_id,
    proxy_bound, machine_binding, was_lent, source_kind, domains, domain_expiries, cookie_count,
    origin_count, created_at, updated_at, last_used_at, wrapped_key, key_reference,
    sealed_payload, sealed_binding
) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
ON CONFLICT (name) DO UPDATE SET
    access_mode=excluded.access_mode,
    browser_family=excluded.browser_family, user_agent=excluded.user_agent,
    locale=excluded.locale, timezone_id=excluded.timezone_id,
    proxy_bound=excluded.proxy_bound, machine_binding=excluded.machine_binding,
    was_lent=excluded.was_lent, source_kind=excluded.source_kind, domains=excluded.domains,
    domain_expiries=excluded.domain_expiries,
    cookie_count=excluded.cookie_count, origin_count=excluded.origin_count,
    created_at=excluded.created_at, updated_at=excluded.updated_at,
    last_used_at=excluded.last_used_at, wrapped_key=excluded.wrapped_key,
    key_reference=excluded.key_reference, sealed_payload=excluded.sealed_payload,
    sealed_binding=excluded.sealed_binding";

fn upsert_row(connection: &Connection, mut p: PreparedSave) -> Result<SavedIdentityInfo, Failure> {
    let existing: Option<(StoredTime, Option<String>)> = connection
        .prepare_cached("SELECT created_at, machine_binding FROM saved_identities WHERE name = ?1")?
        .query_row([p.new_identity.name.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let (created_at, existing_machine) = existing.map_or((p.now, None), |(c, m)| (c.0, m));
    let effective_machine = match p.new_identity.machine_binding {
        Some(bound) => Some(bound),
        None if p.new_identity.preserve_existing_machine_binding => existing_machine,
        None => None,
    };
    let binding = SealedBinding {
        identity_seed: p.new_identity.identity_seed,
        access_mode: p.new_identity.access_mode.clone(),
        browser_family: p.new_identity.browser_family.clone(),
        user_agent: p.new_identity.user_agent.clone(),
        locale: p.new_identity.locale.clone(),
        timezone_id: p.new_identity.timezone_id.clone(),
        proxy_binding: p.new_identity.proxy_binding.take(),
        machine_binding: effective_machine.clone(),
        was_lent: p.new_identity.was_lent,
        narrowing: p.new_identity.narrowing.take(),
    };
    let binding_plaintext =
        Zeroizing::new(
            serde_json::to_vec(&binding).map_err(|error| StoreError::Corrupt {
                name: p.new_identity.name.clone(),
                message: error.to_string(),
            })?,
        );
    let sealed_binding =
        seal_identity_binding(&p.data_key, &p.new_identity.name, &binding_plaintext)
            .map_err(StoreError::Crypto)?;
    connection.prepare_cached(UPSERT_SQL)?.execute(params![
        p.new_identity.name.as_str(),
        p.new_identity.access_mode.as_str(),
        p.new_identity.browser_family.as_str(),
        p.new_identity.user_agent.as_deref(),
        p.new_identity.locale.as_deref(),
        p.new_identity.timezone_id.as_deref(),
        i64::from(p.proxy_bound),
        effective_machine.as_deref(),
        i64::from(p.new_identity.was_lent),
        p.new_identity.source_kind.as_deref(),
        p.domains_json.as_str(),
        p.domain_expiries_json.as_str(),
        p.cookie_count_i64,
        p.origin_count_i64,
        StoredTime(created_at),
        StoredTime(p.now),
        StoredTime(p.now),
        p.wrapped_key.as_slice(),
        p.key_reference.as_str(),
        p.sealed_payload.as_slice(),
        sealed_binding.as_slice(),
    ])?;
    match earliest_domain_expiry(&p.domain_expiries) {
        Some(earliest) => {
            connection
                .prepare_cached(
                    "DELETE FROM cookie_expiry_notifications WHERE name = ?1 AND earliest_expiry <> ?2",
                )?
                .execute(params![
                    p.new_identity.name.as_str(),
                    StoredTime(earliest.earliest_expiry),
                ])?;
        }
        None => {
            connection
                .prepare_cached("DELETE FROM cookie_expiry_notifications WHERE name = ?1")?
                .execute([p.new_identity.name.as_str()])?;
        }
    }
    Ok(SavedIdentityInfo {
        name: p.new_identity.name,
        access_mode: p.new_identity.access_mode,
        browser_family: p.new_identity.browser_family,
        locale: p.new_identity.locale,
        timezone_id: p.new_identity.timezone_id,
        domains: p.domains,
        domain_expiries: p.domain_expiries,
        cookie_count: p.new_identity.cookie_count,
        origin_count: p.new_identity.origin_count,
        was_lent: p.new_identity.was_lent,
        machine_bound: effective_machine.is_some(),
        proxy_bound: p.proxy_bound,
        source_kind: p.new_identity.source_kind,
        created_at,
        updated_at: p.now,
        last_used_at: p.now,
        expires_at: p.max_unused_age.and_then(|age| p.now.checked_add(age)),
        warnings: Vec::new(),
    })
}

#[cfg(test)]
mod tests;
