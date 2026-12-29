//! Accounts (ADR 0149): whether a Daemon knows its person by an Account,
//! `accounts.enabled`, and what its Accounts store holds. The store is one
//! SQLite file per user and major, beside the Operator policy, which only
//! the Daemon opens. It holds the person's one Account, its passkeys'
//! public keys and the SHA-256 of each of its recovery codes and Named
//! tokens: what checks a credential, never a value that signs anyone in.
//!
//! Each field records the protocol minor that added it, as `arrived_in` in
//! its schema (ADR 0096).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, ProtocolVersion, Setting, ValueKind,
};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

fn none() -> Value {
    Value::Null
}

/// `accounts.enabled` (ADR 0149).
pub const ACCOUNTS_ENABLED: Setting = Setting {
    name: "accounts.enabled",
    description: "Whether the Daemon knows its person by an Account, kept in its Accounts store beside the Operator policy. Unset, the default, it is on for `daemon run`, the Exposed Daemon, and off for a machine's Daemon. Off, the Daemon opens no Accounts store and its person is the OS user, on its own machine only. Read once, as the Daemon starts. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Boolean,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What an Accounts store holds, table by table: the schema of the
/// `accounts-store` format.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoredAccounts {
    /// Its Account, the only one; none until its person makes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub account: Option<StoredAccount>,
    /// The Account's passkeys.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub passkeys: Vec<StoredPasskey>,
    /// The Account's recovery codes, each by its hash.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recovery_codes: Vec<StoredRecoveryCode>,
    /// The Account's Named tokens, each by its hash.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub named_tokens: Vec<StoredNamedToken>,
}

/// The Account, as its `account` row holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoredAccount {
    /// The name its person gave it, which a passkey shows.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// When it was made, as RFC 3339.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub created: String,
}

/// One passkey, as its `passkeys` row holds it: what checks its
/// assertions, never its private key, which stays with its authenticator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoredPasskey {
    /// Its credential ID, in unpadded base64url.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub credential_id: String,
    /// Its public key, as the COSE key its registration gave, in unpadded
    /// base64url.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub public_key: String,
    /// When it was added, as RFC 3339.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub added: String,
}

/// One recovery code, as its `recovery_codes` row holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoredRecoveryCode {
    /// The SHA-256 of the code, in lowercase hex.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sha256: String,
    /// When it was used, as RFC 3339; none while it is unused. A code is
    /// used once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub used: Option<String>,
}

/// One Named token, as its `named_tokens` row holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoredNamedToken {
    /// Its name, unique in the Account.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The SHA-256 of its value, in lowercase hex.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sha256: String,
    /// When it was made, as RFC 3339.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub created: String,
    /// Its authority scope (`"full"` or `"read_only"`).
    #[serde(default = "default_token_scope")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub scope: String,
    /// When it was revoked, as RFC 3339; none while active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revoked: Option<String>,
}

fn default_token_scope() -> String {
    "full".to_owned()
}

/// Refusal of an operation whose Connection's Named token lacks authority or has
/// been revoked (ADR 0149).
pub const TOKEN_NOT_AUTHORIZED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "token_not_authorized",
    description: "The Connection's Named token is revoked or its scope does not allow this operation (for example, a read-only token cannot start or stop a Run). Reconnect with an authorized token.",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Why a Named token was refused authority for an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TokenRefusalReason {
    /// The token's scope is read-only and the operation mutates state.
    ReadOnlyScope,
    /// The token has been revoked.
    Revoked,
}

/// What `token_not_authorized` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenNotAuthorizedDetails {
    /// Why the token was refused.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: TokenRefusalReason,
    /// The operation that was refused.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub operation: String,
}

/// What `permission_denied` details: the role, scope, or holder requirement
/// that the caller did not meet (ADRs 0031, 0079 and 0149).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionDeniedDetails {
    /// The role, Named token scope, or control-holder requirement that the
    /// call needs.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub required: String,
}

/// Refusal when the caller's role, Named token scope, or control-lock status
/// does not permit the action (ADRs 0031, 0079 and 0149).
pub const PERMISSION_DENIED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "permission_denied",
    description: "The caller's role, Named token scope, or Live view control-lock status does not allow the action. `required` names what is needed.",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[TOKEN_NOT_AUTHORIZED, PERMISSION_DENIED],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[ACCOUNTS_ENABLED],
    hook_stages: &[],
    shared_type_values: &[],
};
