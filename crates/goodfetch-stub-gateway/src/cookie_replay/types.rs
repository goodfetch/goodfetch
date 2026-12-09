//! Domain types for Goodfetch Cloud's cookie-replay policy and revoked-domain
//! kill switch (ADRs 0015, 0035, 0056, 0096 and 0150; ticket #4599).

use std::collections::BTreeMap;

use goodfetch_protocol::settings::{SettingLimit, SettingLockedDetails, SettingsLayer};
use serde::Deserialize;
use serde_json::{Value, json};

/// Cloud Operator policy file configuring Tenant domain verifications, written
/// target-operator authorizations, initial revocations, and known Cloud Saved
/// identity domain bindings for the Stub gateway.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CookieReplayPolicyFile {
    /// Domains for which the Tenant has completed domain-ownership verification.
    #[serde(default, rename = "verified_domains")]
    pub(crate) verified: Vec<String>,
    /// Domains for which the Tenant has recorded written target-operator
    /// authorization.
    #[serde(default, rename = "authorized_domains")]
    pub(crate) authorized: Vec<String>,
    /// Domains initially placed on Goodfetch Cloud's revoked-domain kill switch.
    #[serde(default, rename = "revoked_domains")]
    pub(crate) revoked: Vec<String>,
    /// Cloud Saved identity names mapped to the domains their stored cookies
    /// target (used to enforce domain verification when replaying a Saved
    /// identity).
    #[serde(default, rename = "saved_identity_domains")]
    pub(crate) saved_identities: BTreeMap<String, Vec<String>>,
}

/// Why Goodfetch Cloud's cookie-replay policy refused a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusalReason {
    /// The target domain lacks Tenant domain-ownership verification or recorded
    /// written target-operator authorization.
    DomainUnverified,
    /// The target domain is on Goodfetch Cloud's revoked-domain kill switch.
    DomainRevoked,
}

impl RefusalReason {
    /// Wire and Audit-log tag.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::DomainUnverified => "domain_unverified",
            Self::DomainRevoked => "domain_revoked",
        }
    }
}

/// Structured refusal returned before Session start or cookie injection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PolicyRefusal {
    /// Setting or surface key refused (`"session.source"`,
    /// `"session.pool.sources"`, or `"session.cookies"`).
    pub(crate) key: &'static str,
    /// The `session.source` kind or operation source (`"cookie_header"`,
    /// `"state_file"`, `"saved_identity"`, `"session_add_cookies"`, etc.).
    pub(crate) source_kind: String,
    /// The offending domain (or `"<undeclared>"` when omitted).
    pub(crate) domain: String,
    /// Why it was refused.
    pub(crate) reason: RefusalReason,
}

impl PolicyRefusal {
    /// Human-readable refusal message.
    #[must_use]
    pub(crate) fn message(&self) -> String {
        match self.reason {
            RefusalReason::DomainUnverified => format!(
                "Goodfetch Cloud refused authenticated cookie replay (`{}`) for unverified domain `{}`: verify Tenant domain ownership, record written target-operator authorization, or run through your own local Browser host (`browser.host.mode = \"personal\"`).",
                self.source_kind, self.domain
            ),
            RefusalReason::DomainRevoked => format!(
                "Goodfetch Cloud refused authenticated cookie replay (`{}`) for revoked domain `{}` under the Cloud revoked-domain kill switch.",
                self.source_kind, self.domain
            ),
        }
    }

    /// Typed `setting_locked` details for JSON-RPC refusal responses (no
    /// Cloud-only error code added to open-source engines, ADRs 0001 and 0096).
    #[must_use]
    pub(crate) fn details(&self) -> SettingLockedDetails {
        let fix = match self.reason {
            RefusalReason::DomainUnverified => format!(
                "Run through your own local Browser host (`browser.host.mode = \"personal\"`), or verify Tenant domain ownership / record written target-operator authorization for `{}` in Cloud Operator policy.",
                self.domain
            ),
            RefusalReason::DomainRevoked => format!(
                "Domain `{}` is revoked on Goodfetch Cloud's kill switch and cannot run authenticated Cloud virtual-browser Sessions.",
                self.domain
            ),
        };
        SettingLockedDetails {
            key: self.key.to_owned(),
            layer: SettingsLayer::Run,
            limit: SettingLimit {
                key: "cloud.cookie_replay_policy".to_owned(),
                value: json!({
                    "reason": self.reason.as_str(),
                    "domain": self.domain,
                    "source_kind": self.source_kind,
                }),
                layer: SettingsLayer::OperatorPolicy,
                origin: None,
            },
            fix,
        }
    }

    /// Cloud Audit log entry recording this refusal.
    #[must_use]
    pub(crate) fn audit_entry(&self, method: &str, run_id: Option<&str>) -> Value {
        json!({
            "event": "cloud_cookie_replay_refused",
            "method": method,
            "run_id": run_id,
            "reason": self.reason.as_str(),
            "domain": self.domain,
            "source_kind": self.source_kind,
        })
    }
}

/// Policy state tracked per started Run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrackedRun {
    /// Whether this Run executes strictly through the customer's own local
    /// Browser host (`browser.host.mode = "personal"`).
    pub(crate) personal_browser_host: bool,
    /// Normalized authenticated target domains bound to Cloud virtual-browser
    /// execution for this Run (empty when anonymous or on a personal Browser
    /// host with local-browser sources).
    pub(crate) domains: Vec<String>,
    /// The revoked domain that terminated this Run under Goodfetch Cloud's
    /// kill switch, if any. Once set, the Run stays revoked permanently across
    /// `run.resume`, `run.new_session`, `run.new_page`, and `run.start`.
    pub(crate) revoked_domain: Option<String>,
}

/// Active Cloud virtual-browser Sessions and Runs that must be terminated when
/// a domain is added to the revoked-domain kill switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RevocationImpact {
    /// Normalized revoked domain.
    pub(crate) domain: String,
    /// Operator-supplied revocation reason.
    pub(crate) reason: String,
    /// Active authenticated `(session_id, run_id)` pairs to close immediately.
    pub(crate) sessions: Vec<(String, String)>,
    /// Active authenticated `run_id`s targeting the revoked domain to stop
    /// immediately.
    pub(crate) runs: Vec<String>,
}
