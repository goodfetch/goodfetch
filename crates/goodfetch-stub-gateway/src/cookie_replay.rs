//! Goodfetch Cloud authenticated cookie-replay boundary and revoked-domain kill
//! switch (ADRs 0015, 0035, 0056, 0096 and 0150; spec #4595, ticket #4599).
//!
//! Enforced exclusively at the Goodfetch Cloud gateway / Cloud Operator policy
//! layer (never inside open-source Collie or Foxhound executables, which remain
//! unmodified and tenant-agnostic per ADRs 0001, 0018 and 0096):
//! - Default-deny for Cloud virtual-browser Runs attempting to import, store,
//!   or replay `storageState`, cookies, a Cloud Saved identity, or a session
//!   export bundle targeting a domain without Tenant domain-ownership
//!   verification or recorded written target-operator authorization.
//! - Permits authenticated Cloud Runs without domain-ownership verification
//!   when execution runs strictly through the customer's own local Browser host
//!   (`browser.host.mode = "personal"`, keeping cookies on the user's device
//!   and authenticated egress on the user's network).
//! - Provides a gateway-enforced revoked-domain kill switch that immediately
//!   refuses new Cloud virtual-browser authenticated Runs/Sessions targeting a
//!   revoked domain and identifies active Cloud authenticated Sessions and Runs
//!   to terminate immediately, with Cloud Audit log records for every
//!   revocation and refusal.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::page::browser_host::{BrowserHostMode, BrowserHostSetting};
use goodfetch_protocol::settings::session_source::{SessionSource, StateFileFormat};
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
    /// Setting or surface key refused (`"session.source"` or `"session.cookies"`).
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
    /// host).
    pub(crate) domains: Vec<String>,
}

/// Active Session tracked for session-to-run routing and immediate Cloud
/// revocation termination.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedSession {
    run_id: String,
    personal_browser_host: bool,
    domains: Vec<String>,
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

/// Gateway-enforced Goodfetch Cloud cookie-replay policy state.
#[derive(Clone, Debug, Default)]
pub(crate) struct CookieReplayPolicy {
    verified_domains: BTreeSet<String>,
    authorized_domains: BTreeSet<String>,
    revoked_domains: BTreeSet<String>,
    saved_identity_domains: BTreeMap<String, Vec<String>>,
    runs: BTreeMap<String, TrackedRun>,
    sessions: BTreeMap<String, TrackedSession>,
}

impl CookieReplayPolicy {
    /// Default-deny policy: zero verified or authorized third-party domains.
    #[must_use]
    pub(crate) fn default_deny() -> Self {
        Self::default()
    }

    /// Parses a [`CookieReplayPolicyFile`] JSON document.
    ///
    /// # Errors
    ///
    /// When the JSON is malformed or names an invalid domain.
    pub(crate) fn from_json_str(text: &str) -> Result<Self, String> {
        let file: CookieReplayPolicyFile =
            serde_json::from_str(text).map_err(|error| format!("invalid policy JSON: {error}"))?;
        let mut policy = Self::default_deny();
        for domain in file.verified {
            let normalized = normalize_domain(&domain)
                .ok_or_else(|| format!("invalid verified domain `{domain}`"))?;
            policy.verified_domains.insert(normalized);
        }
        for domain in file.authorized {
            let normalized = normalize_domain(&domain)
                .ok_or_else(|| format!("invalid authorized domain `{domain}`"))?;
            policy.authorized_domains.insert(normalized);
        }
        for domain in file.revoked {
            let normalized = normalize_domain(&domain)
                .ok_or_else(|| format!("invalid revoked domain `{domain}`"))?;
            policy.revoked_domains.insert(normalized);
        }
        for (name, domains) in file.saved_identities {
            let mut normalized = Vec::with_capacity(domains.len());
            for domain in domains {
                let item = normalize_domain(&domain)
                    .ok_or_else(|| format!("invalid saved identity domain `{domain}`"))?;
                normalized.push(item);
            }
            policy.saved_identity_domains.insert(name, normalized);
        }
        Ok(policy)
    }

    /// Evaluates `run.start` or `crawl.start` `params`, with optional parsed
    /// domains extracted from a readable `state_file` on disk.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when a Cloud virtual-browser Run supplies
    /// authenticated cookies/storage targeting an unverified or revoked domain.
    pub(crate) fn check_start(
        &self,
        params: &Value,
        state_file_domains: Option<&[String]>,
    ) -> Result<TrackedRun, PolicyRefusal> {
        let settings = params.get("settings").unwrap_or(&Value::Null);
        let personal_browser_host = is_personal_browser_host(settings);
        let Some(raw_source) = lookup_setting(settings, "session", "source") else {
            return Ok(TrackedRun {
                personal_browser_host,
                domains: Vec::new(),
            });
        };
        if raw_source.is_null() {
            return Ok(TrackedRun {
                personal_browser_host,
                domains: Vec::new(),
            });
        }
        let domains =
            self.check_raw_source(raw_source, personal_browser_host, state_file_domains)?;
        Ok(TrackedRun {
            personal_browser_host,
            domains,
        })
    }

    /// Evaluates `run.new_session` `params` for `run_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when opening an authenticated Cloud
    /// virtual-browser Session targeting an unverified or revoked domain.
    pub(crate) fn check_new_session(
        &self,
        run_id: &str,
        params: &Value,
        state_file_domains: Option<&[String]>,
    ) -> Result<Vec<String>, PolicyRefusal> {
        let tracked = self.runs.get(run_id).cloned().unwrap_or_default();
        match params.get("source") {
            Some(Value::Null) => Ok(Vec::new()),
            Some(raw_source) => self.check_raw_source(
                raw_source,
                tracked.personal_browser_host,
                state_file_domains,
            ),
            None => {
                if tracked.personal_browser_host || tracked.domains.is_empty() {
                    return Ok(Vec::new());
                }
                self.check_domains("session.source", "run_session_source", &tracked.domains)?;
                Ok(tracked.domains)
            }
        }
    }

    /// Evaluates `identity.import` `params` (importing into Cloud Saved
    /// identity storage always requires domain verification and non-revocation).
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when importing unverified or revoked domains
    /// into Cloud Saved identity storage.
    pub(crate) fn check_identity_import(
        &self,
        params: &Value,
        state_file_domains: Option<&[String]>,
    ) -> Result<(String, Vec<String>), PolicyRefusal> {
        let name = params["name"].as_str().unwrap_or_default().to_owned();
        let raw_source = params.get("source").unwrap_or(&Value::Null);
        let domains = self.check_raw_source(raw_source, false, state_file_domains)?;
        Ok((name, domains))
    }

    /// Evaluates `session.add_cookies` `params` on `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when injecting cookies for an unverified or
    /// revoked domain into a Cloud virtual-browser Session.
    pub(crate) fn check_add_cookies(
        &self,
        session_id: &str,
        params: &Value,
    ) -> Result<Vec<String>, PolicyRefusal> {
        if self.is_personal_session(session_id) {
            return Ok(Vec::new());
        }
        let Some(cookies) = params["cookies"].as_array() else {
            return Ok(Vec::new());
        };
        if cookies.is_empty() {
            return Ok(Vec::new());
        }
        let mut domains = Vec::with_capacity(cookies.len());
        for cookie in cookies {
            let extracted = cookie["domain"]
                .as_str()
                .and_then(normalize_domain)
                .or_else(|| cookie["url"].as_str().and_then(extract_url_host));
            let Some(domain) = extracted else {
                return Err(PolicyRefusal {
                    key: "session.cookies",
                    source_kind: "session_add_cookies".to_owned(),
                    domain: "<undeclared>".to_owned(),
                    reason: RefusalReason::DomainUnverified,
                });
            };
            domains.push(domain);
        }
        self.check_domains("session.cookies", "session_add_cookies", &domains)?;
        Ok(dedup_sorted(domains))
    }

    /// Evaluates `session.save_identity` `params` on `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when saving a Cloud virtual-browser Session
    /// whose domains are unknown, unverified, or revoked.
    pub(crate) fn check_save_identity(
        &self,
        session_id: &str,
        params: &Value,
    ) -> Result<(String, Vec<String>), PolicyRefusal> {
        let name = params["name"].as_str().unwrap_or_default().to_owned();
        let Some(session) = self.sessions.get(session_id) else {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: "saved_identity".to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        };
        if session.domains.is_empty() {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: "saved_identity".to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        }
        self.check_domains("session.source", "saved_identity", &session.domains)?;
        Ok((name, session.domains.clone()))
    }

    /// Records a started Run's policy context.
    pub(crate) fn record_run(&mut self, run_id: String, tracked: TrackedRun) {
        self.runs.insert(run_id, tracked);
    }

    /// Records an active Session for session-to-run routing and Cloud
    /// revocation tracking.
    pub(crate) fn record_session(
        &mut self,
        session_id: String,
        run_id: String,
        domains: Vec<String>,
    ) {
        let personal_browser_host = self
            .runs
            .get(&run_id)
            .is_some_and(|run| run.personal_browser_host);
        self.sessions.insert(
            session_id,
            TrackedSession {
                run_id,
                personal_browser_host,
                domains: if personal_browser_host {
                    Vec::new()
                } else {
                    dedup_sorted(domains)
                },
            },
        );
    }

    /// Returns the Run ID that owns `session_id`, if tracked.
    #[must_use]
    pub(crate) fn run_of_session(&self, session_id: &str) -> Option<&str> {
        self.sessions
            .get(session_id)
            .map(|session| session.run_id.as_str())
    }

    /// Appends verified cookie domains added via `session.add_cookies` to an
    /// active Cloud Session and its owning Run.
    pub(crate) fn record_session_domains(&mut self, session_id: &str, domains: Vec<String>) {
        if domains.is_empty() {
            return;
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.domains.extend(domains.iter().cloned());
            session.domains = dedup_sorted(std::mem::take(&mut session.domains));
            if let Some(run) = self.runs.get_mut(&session.run_id) {
                run.domains.extend(domains);
                run.domains = dedup_sorted(std::mem::take(&mut run.domains));
            }
        }
    }

    /// Records a Cloud Saved identity's verified domains after `identity.import`
    /// or `session.save_identity` succeeds.
    pub(crate) fn record_saved_identity(&mut self, name: String, domains: Vec<String>) {
        if !name.is_empty() {
            self.saved_identity_domains
                .insert(name, dedup_sorted(domains));
        }
    }

    /// Removes a closed Session from active tracking.
    pub(crate) fn remove_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }

    /// Adds `raw_domain` to Goodfetch Cloud's revoked-domain kill switch and
    /// returns every active Cloud virtual-browser authenticated Session and Run
    /// targeting it so the gateway terminates them immediately.
    ///
    /// # Errors
    ///
    /// When `raw_domain` is empty or invalid (e.g. wildcard `*`).
    pub(crate) fn revoke_domain(
        &mut self,
        raw_domain: &str,
        reason: &str,
    ) -> Result<RevocationImpact, String> {
        let domain = normalize_domain(raw_domain)
            .ok_or_else(|| format!("invalid domain to revoke: `{raw_domain}`"))?;
        self.revoked_domains.insert(domain.clone());

        let mut terminated_sessions = Vec::new();
        self.sessions.retain(|session_id, session| {
            let affected = !session.personal_browser_host
                && session
                    .domains
                    .iter()
                    .any(|target| domain_matches(target, &domain));
            if affected {
                terminated_sessions.push((session_id.clone(), session.run_id.clone()));
            }
            !affected
        });

        let mut terminated_runs = Vec::new();
        for (run_id, run) in &self.runs {
            if !run.personal_browser_host
                && run
                    .domains
                    .iter()
                    .any(|target| domain_matches(target, &domain))
            {
                terminated_runs.push(run_id.clone());
            }
        }
        for run_id in &terminated_runs {
            self.runs.remove(run_id);
        }

        Ok(RevocationImpact {
            domain,
            reason: reason.to_owned(),
            sessions: terminated_sessions,
            runs: terminated_runs,
        })
    }

    fn is_personal_session(&self, session_id: &str) -> bool {
        self.sessions
            .get(session_id)
            .is_some_and(|session| session.personal_browser_host)
    }

    fn check_raw_source(
        &self,
        raw_source: &Value,
        personal_browser_host: bool,
        state_file_domains: Option<&[String]>,
    ) -> Result<Vec<String>, PolicyRefusal> {
        let Ok(source) = serde_json::from_value::<SessionSource>(raw_source.clone()) else {
            // Unparsable `session.source` is refused fail-closed on Cloud
            // virtual browsers; let the engine return `setting_invalid` only
            // when running on a personal Browser host without cookie uploads.
            if personal_browser_host {
                return Ok(Vec::new());
            }
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: raw_source["kind"].as_str().unwrap_or("unknown").to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        };

        match &source {
            // Local-browser sources keep cookies strictly on the user's device
            // when executed through the customer's own local Browser host
            // (`browser.host.mode = "personal"`, ADRs 0056 and 0096).
            SessionSource::RunningBrowser { .. }
            | SessionSource::ProfileDirectory { .. }
            | SessionSource::InstalledBrowser { .. }
            | SessionSource::CdpUrl { .. }
                if personal_browser_host =>
            {
                Ok(Vec::new())
            }
            SessionSource::CookieHeader { domain, .. } => {
                let normalized = normalize_domain(domain).ok_or_else(|| PolicyRefusal {
                    key: "session.source",
                    source_kind: "cookie_header".to_owned(),
                    domain: domain.clone(),
                    reason: RefusalReason::DomainUnverified,
                })?;
                self.check_domains(
                    "session.source",
                    "cookie_header",
                    std::slice::from_ref(&normalized),
                )?;
                Ok(vec![normalized])
            }
            SessionSource::StateFile {
                format, domains, ..
            } => self.check_state_file(*format, domains.as_deref(), state_file_domains),
            SessionSource::SavedIdentity { name } => self.check_saved_identity(name),
            SessionSource::ProfileDirectory { domains, .. }
            | SessionSource::InstalledBrowser { domains, .. }
            | SessionSource::RunningBrowser { domains, .. } => {
                let source_kind = source_kind_name(&source);
                self.check_declared_list(source_kind, domains)
            }
            SessionSource::CdpUrl { domains, .. } => {
                let Some(domains) = domains else {
                    return Err(PolicyRefusal {
                        key: "session.source",
                        source_kind: "cdp_url".to_owned(),
                        domain: "<undeclared>".to_owned(),
                        reason: RefusalReason::DomainUnverified,
                    });
                };
                self.check_declared_list("cdp_url", domains)
            }
        }
    }

    fn check_state_file(
        &self,
        format: Option<StateFileFormat>,
        declared_domains: Option<&[String]>,
        state_file_domains: Option<&[String]>,
    ) -> Result<Vec<String>, PolicyRefusal> {
        let source_kind = match format {
            Some(StateFileFormat::SessionExport) => "session_export",
            Some(StateFileFormat::StorageState) => "storage_state",
            Some(StateFileFormat::CookiesTxt) => "cookies_txt",
            Some(StateFileFormat::CdpCookies) => "cdp_cookies",
            None => "state_file",
        };
        let mut collected = Vec::new();
        for raw in declared_domains
            .into_iter()
            .flatten()
            .chain(state_file_domains.into_iter().flatten())
        {
            let normalized = normalize_domain(raw).ok_or_else(|| PolicyRefusal {
                key: "session.source",
                source_kind: source_kind.to_owned(),
                domain: raw.clone(),
                reason: RefusalReason::DomainUnverified,
            })?;
            collected.push(normalized);
        }
        if collected.is_empty() {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: source_kind.to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        }
        let unique = dedup_sorted(collected);
        self.check_domains("session.source", source_kind, &unique)?;
        Ok(unique)
    }

    fn check_saved_identity(&self, name: &str) -> Result<Vec<String>, PolicyRefusal> {
        let Some(domains) = self
            .saved_identity_domains
            .get(name)
            .filter(|domains| !domains.is_empty())
        else {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: "saved_identity".to_owned(),
                domain: format!("saved_identity:{name}"),
                reason: RefusalReason::DomainUnverified,
            });
        };
        self.check_domains("session.source", "saved_identity", domains)?;
        Ok(domains.clone())
    }

    fn check_declared_list(
        &self,
        source_kind: &str,
        domains: &[String],
    ) -> Result<Vec<String>, PolicyRefusal> {
        if domains.is_empty() {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: source_kind.to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        }
        let mut normalized = Vec::with_capacity(domains.len());
        for raw in domains {
            let domain = normalize_domain(raw).ok_or_else(|| PolicyRefusal {
                key: "session.source",
                source_kind: source_kind.to_owned(),
                domain: raw.clone(),
                reason: RefusalReason::DomainUnverified,
            })?;
            normalized.push(domain);
        }
        let unique = dedup_sorted(normalized);
        self.check_domains("session.source", source_kind, &unique)?;
        Ok(unique)
    }

    fn check_domains(
        &self,
        key: &'static str,
        source_kind: &str,
        domains: &[String],
    ) -> Result<(), PolicyRefusal> {
        for domain in domains {
            if self
                .revoked_domains
                .iter()
                .any(|revoked| domain_matches(domain, revoked))
            {
                return Err(PolicyRefusal {
                    key,
                    source_kind: source_kind.to_owned(),
                    domain: domain.clone(),
                    reason: RefusalReason::DomainRevoked,
                });
            }
            let permitted = self
                .verified_domains
                .iter()
                .chain(&self.authorized_domains)
                .any(|allowed| domain_matches(domain, allowed));
            if !permitted {
                return Err(PolicyRefusal {
                    key,
                    source_kind: source_kind.to_owned(),
                    domain: domain.clone(),
                    reason: RefusalReason::DomainUnverified,
                });
            }
        }
        Ok(())
    }
}

/// Returns the `state_file` path referenced in `params`, if any, so the
/// gateway can read cookie/origin domains from it on a blocking thread before
/// evaluating the policy.
#[must_use]
pub(crate) fn state_file_path_from_params(method: &str, params: &Value) -> Option<String> {
    let raw_source = match method {
        "run.start" | "crawl.start" => lookup_setting(
            params.get("settings").unwrap_or(&Value::Null),
            "session",
            "source",
        ),
        "run.new_session" | "identity.import" => params.get("source"),
        _ => None,
    }?;
    let source = serde_json::from_value::<SessionSource>(raw_source.clone()).ok()?;
    match source {
        SessionSource::StateFile { path, .. } => Some(path),
        _ => None,
    }
}

/// Extracts cookie and storage origin domains from a plaintext `storageState`
/// JSON document, a CDP cookie JSON array, or a Netscape `cookies.txt` file.
/// Returns `None` for encrypted `session_export` bundles or unparsable input.
#[must_use]
pub(crate) fn extract_domains_from_state_file_text(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let mut domains = Vec::new();
        if let Some(cookies) = value.get("cookies").and_then(Value::as_array) {
            for cookie in cookies {
                if let Some(domain) = cookie.get("domain").and_then(Value::as_str) {
                    domains.push(domain.to_owned());
                }
            }
        }
        if let Some(origins) = value.get("origins").and_then(Value::as_array) {
            for origin in origins {
                if let Some(url) = origin.get("origin").and_then(Value::as_str)
                    && let Some(host) = extract_url_host(url)
                {
                    domains.push(host);
                }
            }
        }
        if let Some(array) = value.as_array() {
            for cookie in array {
                if let Some(domain) = cookie.get("domain").and_then(Value::as_str) {
                    domains.push(domain.to_owned());
                }
            }
        }
        return (!domains.is_empty()).then_some(domains);
    }

    // Netscape cookies.txt fallback: 7 tab-separated columns where column 0 is
    // the cookie domain.
    let mut domains = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || (line.starts_with('#') && !line.starts_with("#HttpOnly_")) {
            continue;
        }
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let mut columns = line.split('\t');
        if let (Some(domain), Some(_), Some(_), Some(_), Some(_), Some(_), Some(_)) = (
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
        ) {
            domains.push(domain.to_owned());
        }
    }
    (!domains.is_empty()).then_some(domains)
}

fn source_kind_name(source: &SessionSource) -> &'static str {
    match source {
        SessionSource::SavedIdentity { .. } => "saved_identity",
        SessionSource::StateFile { .. } => "state_file",
        SessionSource::CookieHeader { .. } => "cookie_header",
        SessionSource::ProfileDirectory { .. } => "profile_directory",
        SessionSource::InstalledBrowser { .. } => "installed_browser",
        SessionSource::RunningBrowser { .. } => "running_browser",
        SessionSource::CdpUrl { .. } => "cdp_url",
    }
}

fn is_personal_browser_host(settings: &Value) -> bool {
    let Some(raw) = lookup_setting(settings, "browser", "host") else {
        return false;
    };
    serde_json::from_value::<BrowserHostSetting>(raw.clone())
        .is_ok_and(|setting| setting.effective_mode() == BrowserHostMode::Personal)
}

/// Looks up a two-segment setting key in either nested (`{ "session": { "source": ... } }`)
/// or dotted (`{ "session.source": ... }`) JSON form.
fn lookup_setting<'a>(settings: &'a Value, group: &str, field: &str) -> Option<&'a Value> {
    let dotted = format!("{group}.{field}");
    settings
        .get(&dotted)
        .or_else(|| settings.get(group).and_then(|section| section.get(field)))
}

/// Normalizes a domain name (lowercase, trims whitespace and leading/trailing
/// dots). Rejects empty strings, wildcards (`*`), or whitespace.
#[must_use]
pub(crate) fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.contains('*')
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains('/')
    {
        return None;
    }
    Some(trimmed)
}

/// Extracts the normalized host from an `http://` or `https://` URL string.
fn extract_url_host(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    normalize_domain(host)
}

/// Whether `target` equals `allowed` or is a strict subdomain of `allowed`.
#[must_use]
pub(crate) fn domain_matches(target: &str, allowed: &str) -> bool {
    target == allowed
        || target
            .strip_suffix(allowed)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn dedup_sorted(mut items: Vec<String>) -> Vec<String> {
    items.sort_unstable();
    items.dedup();
    items
}

#[cfg(test)]
mod tests;
