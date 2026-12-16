//! Who a Connection is (ADR 0149): its principal, resolved once at its
//! `hello` from how it reached the engine and held on the Connection, so
//! that dispatch reads it from memory and reads no store per message (ADR
//! 0140's `E1.store_reads`). For now a principal is the OS user, on a local
//! carriage, or a token's holder, on any other; an Account, a Named token's
//! scope and a Live view grant join it with the tickets that build them.
//!
//! A Daemon with accounts (`accounts.enabled`) holds its Accounts store,
//! opened once as it starts ([`AccountsStore`]); one without opens none and
//! knows only the OS user.

mod store;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use goodfetch_protocol::accounts::{ACCOUNTS_ENABLED, TokenRefusalReason};
use goodfetch_protocol::catalog::{Operation, OperationClass};
use goodfetch_protocol::connection::Surface;

pub use store::{AccountsStore, AccountsStoreError, NamedTokenLookup, NamedTokenRecord};

use crate::settings::{Resolved, get_or_default};
use crate::sync::Mutex;

/// Whether a Daemon resolving `settings` has accounts: `accounts.enabled`
/// when it is set, and otherwise whether the Daemon is `exposed`, as
/// `daemon run` is and a machine's Daemon is not.
pub fn enabled(settings: Option<&Resolved>, exposed: bool) -> bool {
    get_or_default::<Option<bool>>(settings, &ACCOUNTS_ENABLED).unwrap_or(exposed)
}

/// How a Connection reached the engine, as who it may be reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Carriage {
    /// An Attached engine's stdio or private endpoint, or a machine's
    /// Daemon's own listener, opened with its token: only the OS user
    /// reaches it.
    Local,
    /// An Exposed Daemon's address, even at loopback, where a proxy carries
    /// other machines' Connections (ADR 0049), or a Connection a gateway
    /// relays: whoever holds the token reaches it.
    Remote,
}

/// Authority scope granted to a Named token (ADR 0149).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TokenScope {
    /// Full program authority (reads and writes).
    #[default]
    Full,
    /// Read-only authority: permits [`OperationClass::Read`] operations only
    /// and grants no authority to start, stop, or mutate Runs.
    ReadOnly,
}

impl TokenScope {
    /// Parses a stored scope name (`"full"` or `"read_only"`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "full" => Some(Self::Full),
            "read_only" => Some(Self::ReadOnly),
            _ => None,
        }
    }

    /// Its canonical stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ReadOnly => "read_only",
        }
    }

    /// Whether this scope permits mutating operations.
    pub fn allows_mutation(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Whether this scope permits an operation of `class`.
    pub fn allows(self, class: OperationClass) -> bool {
        match self {
            Self::Full => true,
            Self::ReadOnly => matches!(class, OperationClass::Read),
        }
    }
}

/// In-memory set of revoked Named token names, synchronized on token
/// revocation so per-message authority checks perform zero store reads
/// (`E1.store_reads = 0`, ADRs 0140 and 0149).
#[derive(Debug, Default)]
pub struct RevocationSet {
    any_revoked: AtomicBool,
    revoked: Mutex<HashSet<String>>,
}

impl RevocationSet {
    /// Builds an in-memory set initialized with `names` already revoked.
    pub fn from_revoked(names: impl IntoIterator<Item = String>) -> Self {
        let set: HashSet<String> = names.into_iter().collect();
        let any = !set.is_empty();
        Self {
            any_revoked: AtomicBool::new(any),
            revoked: Mutex::new(set),
        }
    }

    /// Records `name` as revoked in memory so already-open Connections fail
    /// subsequent calls immediately with zero store reads.
    pub fn mark_revoked(&self, name: &str) {
        self.revoked.lock().insert(name.to_owned());
        self.any_revoked.store(true, Ordering::Release);
    }

    /// Whether `name` has been revoked. Fast-paths with one atomic load when
    /// no token is revoked.
    pub fn is_revoked(&self, name: &str) -> bool {
        if !self.any_revoked.load(Ordering::Acquire) {
            return false;
        }
        self.revoked.lock().contains(name)
    }
}

/// Resolved in-memory grant for an authenticated Named token, held on a
/// Connection for its lifetime (ADR 0149).
#[derive(Clone, Debug)]
pub struct NamedTokenGrant {
    /// The Named token's unique name.
    pub name: Arc<str>,
    /// The authority scope granted to this token.
    pub scope: TokenScope,
    /// Shared in-memory revocation registry updated when any token is revoked.
    pub revocations: Arc<RevocationSet>,
}

impl NamedTokenGrant {
    /// Whether this Named token has been revoked since `hello`.
    pub fn is_revoked(&self) -> bool {
        self.revocations.is_revoked(&self.name)
    }
}

impl PartialEq for NamedTokenGrant {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.scope == other.scope
    }
}

impl Eq for NamedTokenGrant {}

/// Who a Connection is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Principal {
    /// The OS user, on a local carriage: a person surface there answers
    /// as the person, as ADR 0029 has it.
    OsUser,
    /// Whoever holds the token its carriage asked for, whose surface claim
    /// counts for nothing: no person, until a Checked person arrives.
    TokenHolder,
    /// Holder of a Named token resolved once at `hello` from `AccountsStore`
    /// (ADR 0149): carries its scope and an in-memory revocation handle.
    NamedToken(NamedTokenGrant),
}

impl Principal {
    /// Who a Connection that reached the engine on `carriage` is.
    pub(crate) fn of(carriage: Carriage) -> Self {
        match carriage {
            Carriage::Local => Self::OsUser,
            Carriage::Remote => Self::TokenHolder,
        }
    }

    /// A Connection authenticated by a Named token grant.
    pub fn named_token(grant: NamedTokenGrant) -> Self {
        Self::NamedToken(grant)
    }

    /// Whether a Connection of this principal, its `hello` claiming
    /// `surface`, answers as a person: gives a person-only answer, and
    /// names the person it acts for in what it does.
    pub(crate) fn answers_as_a_person(&self, surface: Surface) -> bool {
        match self {
            Self::OsUser => surface.is_a_person(),
            Self::TokenHolder | Self::NamedToken(_) => false,
        }
    }

    /// The authority scope of this principal (`TokenScope::Full` for the OS
    /// user and Daemon/program token holders).
    pub fn scope(&self) -> TokenScope {
        match self {
            Self::OsUser | Self::TokenHolder => TokenScope::Full,
            Self::NamedToken(grant) => grant.scope,
        }
    }

    /// Whether this principal's credential has been revoked (in-memory check,
    /// zero store reads).
    pub fn is_revoked(&self) -> bool {
        match self {
            Self::OsUser | Self::TokenHolder => false,
            Self::NamedToken(grant) => grant.is_revoked(),
        }
    }

    /// The Named token's name, if this principal authenticated with one.
    pub fn token_name(&self) -> Option<&str> {
        match self {
            Self::NamedToken(grant) => Some(&grant.name),
            Self::OsUser | Self::TokenHolder => None,
        }
    }

    /// Checks in memory whether this principal may invoke `operation`.
    ///
    /// # Errors
    ///
    /// `Revoked` when a Named token has been revoked, or `ReadOnlyScope` when a
    /// read-only token attempts a mutating operation.
    pub fn check_operation(&self, operation: &'static Operation) -> Result<(), TokenRefusalReason> {
        if self.is_revoked() {
            return Err(TokenRefusalReason::Revoked);
        }
        if !self.scope().allows(operation.class) {
            return Err(TokenRefusalReason::ReadOnlyScope);
        }
        Ok(())
    }
}
