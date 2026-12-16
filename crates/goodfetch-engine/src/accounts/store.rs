//! The Accounts store (ADR 0149): one SQLite file per user and major,
//! beside the Operator policy, which only the Daemon of its major opens,
//! once, as it starts, when it has accounts. It holds the person's one
//! Account, its passkeys' public keys and the SHA-256 of each of its
//! recovery codes and Named tokens: what checks a credential, never a value
//! that signs anyone in, and no key file sits beside it. A recovery code or
//! a Named token is drawn from the OS generator with at least 128 bits, so
//! one SHA-256 of it is as hard to reverse as the value is to guess, and
//! checking one needs no key of its own.
//!
//! It keeps ADR 0030's default version rule: an engine reads its own major
//! up to its own minor. Its one connection is opened with every statement
//! prepared, so no call prepares one (ADR 0140), and its calls block:
//! callers run them under their owner's blocking policy.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::{RevocationSet, TokenScope};
use crate::sync::{Mutex, MutexGuard};

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use goodfetch_protocol::accounts::StoredAccount;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::{ACCOUNTS_STORE, Compatibility};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension as _};
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};

use crate::home::Home;
use crate::sqlite_store::{
    self, Access, Durability, File, Folder, OpenError, Opening, Schema, Wait,
};

/// The tables of this version. A newer minor only adds tables and columns,
/// each column with a default.
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS account (
        id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
        name TEXT NOT NULL,
        created TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS passkeys (
        credential_id TEXT NOT NULL PRIMARY KEY,
        public_key TEXT NOT NULL,
        added TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS recovery_codes (
        sha256 TEXT NOT NULL PRIMARY KEY,
        used TEXT
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS named_tokens (
        name TEXT NOT NULL PRIMARY KEY,
        sha256 TEXT NOT NULL UNIQUE,
        created TEXT NOT NULL,
        scope TEXT NOT NULL DEFAULT 'full',
        revoked TEXT
    ) STRICT",
];

const ACCOUNT: &str = "SELECT name, created FROM account WHERE id = 1";
const MAKE_ACCOUNT: &str =
    "INSERT INTO account (id, name, created) VALUES (1, ?1, ?2) ON CONFLICT (id) DO NOTHING";
const ADD_PASSKEY: &str =
    "INSERT INTO passkeys (credential_id, public_key, added) VALUES (?1, ?2, ?3)";
const PASSKEY: &str = "SELECT public_key FROM passkeys WHERE credential_id = ?1";
const FORGET_RECOVERY_CODES: &str = "DELETE FROM recovery_codes";
const ADD_RECOVERY_CODE: &str =
    "INSERT INTO recovery_codes (sha256) VALUES (?1) ON CONFLICT (sha256) DO NOTHING";
const USE_RECOVERY_CODE: &str =
    "UPDATE recovery_codes SET used = ?2 WHERE sha256 = ?1 AND used IS NULL";
const ADD_NAMED_TOKEN: &str =
    "INSERT INTO named_tokens (name, sha256, created, scope) VALUES (?1, ?2, ?3, ?4)";
const NAMED_TOKEN: &str = "SELECT name, scope, revoked FROM named_tokens WHERE sha256 = ?1";
const REVOKE_NAMED_TOKEN: &str =
    "UPDATE named_tokens SET revoked = ?2 WHERE name = ?1 AND revoked IS NULL";
const REVOKED_NAMED_TOKENS: &str = "SELECT name FROM named_tokens WHERE revoked IS NOT NULL";
const ROLLBACK: &str = "ROLLBACK";

/// Every statement the store runs but the `BEGIN` and `COMMIT` of its
/// transactions, each prepared as it opens.
const STATEMENTS: &[&str] = &[
    ACCOUNT,
    MAKE_ACCOUNT,
    ADD_PASSKEY,
    PASSKEY,
    FORGET_RECOVERY_CODES,
    ADD_RECOVERY_CODE,
    USE_RECOVERY_CODE,
    ADD_NAMED_TOKEN,
    NAMED_TOKEN,
    REVOKE_NAMED_TOKEN,
    REVOKED_NAMED_TOKENS,
    ROLLBACK,
];

/// Why the Accounts store could not be opened, read or written.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AccountsStoreError {
    /// SQLite or the file system failed; a write committed nothing.
    #[error("the Accounts store at `{path}`: {message}")]
    Sqlite {
        /// The store's file.
        path: PathBuf,
        /// What failed.
        message: String,
    },
    /// The store is of a version this engine cannot read (ADR 0030).
    #[error("the Accounts store is {found}, which this engine cannot read")]
    Format {
        /// The store's version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
    },
}

/// How a caller identifies a Named token when looking it up in [`AccountsStore`].
#[derive(Clone, Copy, Debug)]
pub enum NamedTokenLookup<'a> {
    /// The raw token secret, hashed before lookup.
    Secret(&'a SecretString),
    /// The lowercase hex SHA-256 of the token secret.
    Sha256(&'a str),
}

impl<'a> From<&'a SecretString> for NamedTokenLookup<'a> {
    fn from(secret: &'a SecretString) -> Self {
        Self::Secret(secret)
    }
}

/// Metadata of a Named token returned by [`AccountsStore::named_token_record`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedTokenRecord {
    /// Its unique name.
    pub name: String,
    /// Its authority scope.
    pub scope: TokenScope,
    /// Whether it has been revoked.
    pub revoked: bool,
}

/// The Accounts store, open.
#[derive(Debug)]
pub struct AccountsStore {
    path: PathBuf,
    connection: Mutex<Connection>,
    revocations: Arc<RevocationSet>,
}

impl AccountsStore {
    /// Opens the store of `home`'s major of `version`, creating it when it
    /// does not exist.
    ///
    /// # Errors
    ///
    /// As [`AccountsStore::open`].
    pub fn of(home: &Home, version: &ProductVersion) -> Result<Self, AccountsStoreError> {
        Self::of_with_timeout(
            home,
            version,
            crate::waits::Waits::catalog_defaults().store_busy,
        )
    }

    /// Opens the store of `home`'s major of `version`, waiting up to
    /// `busy_timeout` for another connection's lock.
    ///
    /// # Errors
    ///
    /// As [`AccountsStore::open`].
    pub fn of_with_timeout(
        home: &Home,
        version: &ProductVersion,
        busy_timeout: Duration,
    ) -> Result<Self, AccountsStoreError> {
        Self::open_with_timeout(&home.accounts_store(version), None, busy_timeout)
    }

    /// Opens the store at `path`, through the SQLite VFS named `vfs` (none
    /// in production, ADR 0060), creating it and its folder when they do
    /// not exist, and prepares every statement it runs.
    ///
    /// # Errors
    ///
    /// `Format` for a store of a version this engine cannot read, `Sqlite`
    /// when it cannot be opened.
    pub fn open(path: &Path, vfs: Option<&str>) -> Result<Self, AccountsStoreError> {
        Self::open_with_timeout(
            path,
            vfs,
            crate::waits::Waits::catalog_defaults().store_busy,
        )
    }

    /// Opens the store at `path`, waiting up to `busy_timeout` for another
    /// connection's lock.
    ///
    /// # Errors
    ///
    /// As [`AccountsStore::open`].
    pub fn open_with_timeout(
        path: &Path,
        vfs: Option<&str>,
        busy_timeout: Duration,
    ) -> Result<Self, AccountsStoreError> {
        let failed = |error: &dyn std::fmt::Display| sqlite_error(path, error);
        let connection = File::new(path, vfs)
            .open(&Opening {
                folder: Folder::Make,
                access: Access::Create,
                wait: Wait::Busy(busy_timeout),
                durability: Durability::SYNCED,
                counting: None,
                schema: Some(Schema {
                    format: &ACCOUNTS_STORE,
                    statements: &[SCHEMA],
                }),
            })
            .map_err(|error| match error {
                OpenError::Format(refusal) => AccountsStoreError::Format {
                    found: refusal.found,
                    compatibility: refusal.compatibility,
                },
                other => failed(&other),
            })?;
        // Ensure older pre-release Accounts store files gain `scope` and
        // `revoked` columns before preparing statements.
        ensure_named_token_columns(&connection).map_err(|error| failed(&error))?;
        // A forgotten recovery code's or Named token's page is zeroed, so
        // the file keeps no hash its Account no longer holds.
        connection
            .pragma_update(None, "secure_delete", "ON")
            .map_err(|error| failed(&error))?;
        // `BEGIN` and `COMMIT` are the two beside `STATEMENTS`.
        connection.set_prepared_statement_cache_capacity(STATEMENTS.len() + 2);
        sqlite_store::prepare_immediate(&connection, STATEMENTS).map_err(|error| failed(&error))?;
        let revoked_names: Vec<String> = {
            let mut stmt = connection
                .prepare_cached(REVOKED_NAMED_TOKENS)
                .map_err(|error| failed(&error))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| failed(&error))?;
            rows.collect::<rusqlite::Result<_>>()
                .map_err(|error| failed(&error))?
        };
        Ok(Self {
            path: path.to_owned(),
            connection: Mutex::new(connection),
            revocations: Arc::new(RevocationSet::from_revoked(revoked_names)),
        })
    }

    /// Its file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Its Account, if its person made one.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be read.
    pub fn account(&self) -> Result<Option<StoredAccount>, AccountsStoreError> {
        self.on(|connection| {
            connection
                .prepare_cached(ACCOUNT)?
                .query_row([], |row| {
                    Ok(StoredAccount {
                        name: row.get(0)?,
                        created: row.get(1)?,
                    })
                })
                .optional()
        })
    }

    /// Makes its Account, named `name`, at `now`, unless it holds one:
    /// whether it made it.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written.
    pub fn make_account(&self, name: &str, now: Timestamp) -> Result<bool, AccountsStoreError> {
        self.on(|connection| {
            let made = connection
                .prepare_cached(MAKE_ACCOUNT)?
                .execute((name, now.to_string()))?;
            Ok(made == 1)
        })
    }

    /// Adds the passkey `credential_id`, whose COSE public key is
    /// `public_key`, at `now`.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written, as when it holds that passkey
    /// already.
    pub fn add_passkey(
        &self,
        credential_id: &[u8],
        public_key: &[u8],
        now: Timestamp,
    ) -> Result<(), AccountsStoreError> {
        self.on(|connection| {
            connection.prepare_cached(ADD_PASSKEY)?.execute((
                BASE64URL_NOPAD.encode(credential_id),
                BASE64URL_NOPAD.encode(public_key),
                now.to_string(),
            ))?;
            Ok(())
        })
    }

    /// The COSE public key of the passkey `credential_id`, if it holds it.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be read, or the key it holds is no base64url.
    pub fn passkey(&self, credential_id: &[u8]) -> Result<Option<Vec<u8>>, AccountsStoreError> {
        let stored: Option<String> = self.on(|connection| {
            connection
                .prepare_cached(PASSKEY)?
                .query_row([BASE64URL_NOPAD.encode(credential_id)], |row| row.get(0))
                .optional()
        })?;
        stored
            .map(|key| BASE64URL_NOPAD.decode(key.as_bytes()))
            .transpose()
            .map_err(|error| sqlite_error(&self.path, &error))
    }

    /// Replaces its recovery codes with `codes`, each kept as its hash.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written; it then keeps the codes it held.
    pub fn replace_recovery_codes(&self, codes: &[SecretString]) -> Result<(), AccountsStoreError> {
        self.on(|connection| {
            sqlite_store::immediate(connection, |connection| {
                connection
                    .prepare_cached(FORGET_RECOVERY_CODES)?
                    .execute([])?;
                let mut add = connection.prepare_cached(ADD_RECOVERY_CODE)?;
                for code in codes {
                    add.execute([hash(code)])?;
                }
                Ok(())
            })
        })
    }

    /// Uses the recovery code `code` at `now`: whether it is one of its
    /// codes, unused until now. A code is used once.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written.
    pub fn use_recovery_code(
        &self,
        code: &SecretString,
        now: Timestamp,
    ) -> Result<bool, AccountsStoreError> {
        self.on(|connection| {
            let used = connection
                .prepare_cached(USE_RECOVERY_CODE)?
                .execute((hash(code), now.to_string()))?;
            Ok(used == 1)
        })
    }

    /// Adds the Named token `name`, whose value is `value`, kept as its
    /// hash, at `now` with [`TokenScope::Full`].
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written, as when it holds a token of that
    /// name already.
    pub fn add_named_token(
        &self,
        name: &str,
        value: &SecretString,
        now: Timestamp,
    ) -> Result<(), AccountsStoreError> {
        self.add_scoped_named_token(name, value, TokenScope::Full, now)
    }

    /// Adds the Named token `name`, whose value is `value`, kept as its hash,
    /// with `scope`, at `now`.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written, as when it holds a token of that
    /// name already.
    pub fn add_scoped_named_token(
        &self,
        name: &str,
        value: &SecretString,
        scope: TokenScope,
        now: Timestamp,
    ) -> Result<(), AccountsStoreError> {
        self.on(|connection| {
            connection.prepare_cached(ADD_NAMED_TOKEN)?.execute((
                name,
                hash(value),
                now.to_string(),
                scope.as_str(),
            ))?;
            Ok(())
        })
    }

    /// Revokes the Named token `name` at `now` and marks it revoked in memory
    /// so already-open Connections fail subsequent calls immediately without
    /// querying SQLite (`E1.store_reads = 0`). Returns whether an active token
    /// was revoked.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be written.
    pub fn revoke_named_token(
        &self,
        name: &str,
        now: Timestamp,
    ) -> Result<bool, AccountsStoreError> {
        let updated = self.on(|connection| {
            connection
                .prepare_cached(REVOKE_NAMED_TOKEN)?
                .execute((name, now.to_string()))
        })?;
        if updated == 1 {
            self.revocations.mark_revoked(name);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// The shared in-memory revocation registry for Connections authenticated
    /// against this store.
    pub fn revocations(&self) -> Arc<RevocationSet> {
        Arc::clone(&self.revocations)
    }

    /// The name of its active (non-revoked) Named token matching `key`, if it
    /// holds one.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be read.
    pub fn named_token<'a>(
        &self,
        key: impl Into<NamedTokenLookup<'a>>,
    ) -> Result<Option<String>, AccountsStoreError> {
        Ok(self
            .named_token_record(key)?
            .filter(|record| !record.revoked)
            .map(|record| record.name))
    }

    /// The Named token record (name, scope, and revocation state) matching
    /// `key`, if the store holds one.
    ///
    /// # Errors
    ///
    /// `Sqlite` when it cannot be read or holds an unrecognized scope.
    pub fn named_token_record<'a>(
        &self,
        key: impl Into<NamedTokenLookup<'a>>,
    ) -> Result<Option<NamedTokenRecord>, AccountsStoreError> {
        let hashed;
        let sha256 = match key.into() {
            NamedTokenLookup::Secret(value) => {
                hashed = hash(value);
                hashed.as_str()
            }
            NamedTokenLookup::Sha256(sha256) => sha256,
        };
        let found: Option<(String, String, Option<String>)> = self.on(|connection| {
            connection
                .prepare_cached(NAMED_TOKEN)?
                .query_row([sha256], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()
        })?;
        let Some((name, scope_text, revoked)) = found else {
            return Ok(None);
        };
        let scope = TokenScope::parse(&scope_text).ok_or_else(|| {
            sqlite_error(
                &self.path,
                &format!("unknown Named token scope `{scope_text}`"),
            )
        })?;
        Ok(Some(NamedTokenRecord {
            name,
            scope,
            revoked: revoked.is_some(),
        }))
    }

    /// Runs `work` on its connection, held for the length of the call.
    fn on<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, AccountsStoreError> {
        let connection = self.connection();
        work(&connection).map_err(|error| sqlite_error(&self.path, &error))
    }

    /// Its connection; an interrupted lock is never read past (ADR 0148).
    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock()
    }
}

/// Ensures older pre-release `accounts-store.sqlite` files carry the `scope`
/// and `revoked` columns on `named_tokens`.
#[expect(
    clippy::disallowed_methods,
    reason = "one-time DDL schema migration runs once when opening the accounts store"
)]
fn ensure_named_token_columns(connection: &Connection) -> rusqlite::Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(named_tokens)")?;
    let columns: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !columns.iter().any(|name| name == "scope") {
        connection.execute(
            "ALTER TABLE named_tokens ADD COLUMN scope TEXT NOT NULL DEFAULT 'full'",
            [],
        )?;
    }
    if !columns.iter().any(|name| name == "revoked") {
        connection.execute("ALTER TABLE named_tokens ADD COLUMN revoked TEXT", [])?;
    }
    Ok(())
}

/// What the store keeps of a recovery code or a Named token: its SHA-256,
/// in lowercase hex.
fn hash(secret: &SecretString) -> String {
    HEXLOWER.encode(&Sha256::digest(secret.expose_secret().as_bytes()))
}

fn sqlite_error(path: &Path, error: &dyn std::fmt::Display) -> AccountsStoreError {
    AccountsStoreError::Sqlite {
        path: path.to_owned(),
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests;
