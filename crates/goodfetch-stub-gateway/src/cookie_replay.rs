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

mod parsing;
mod types;

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::settings::session_source::{SessionSource, StateFileFormat};
use serde_json::Value;

use self::parsing::{
    ExtractedSource, dedup_sorted, domain_matches, explicit_browser_host_is_personal,
    extract_start_sources, extract_url_host, is_personal_browser_host, normalize_domain,
};
pub(crate) use self::parsing::{
    START_METHODS, StateFileDomains, extract_domains_from_state_file_text,
    state_file_paths_from_params,
};
use self::types::CookieReplayPolicyFile;
pub(crate) use self::types::{PolicyRefusal, RefusalReason, RevocationImpact, TrackedRun};

/// Active, closed, or revoked Session tracked for session-to-run routing and
/// immediate Cloud revocation termination.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedSession {
    run_id: String,
    domains: Vec<String>,
    /// False once closed by the client or terminated by the kill switch.
    active: bool,
    /// The revoked domain that terminated this Session under the kill switch.
    revoked_domain: Option<String>,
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
    pages: BTreeMap<String, String>,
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

    /// Evaluates `run.start`, `crawl.start`, `recipe.start`, or
    /// `catalog_run.start` `params`, with parsed domains extracted from every
    /// readable `state_file` on disk keyed by path.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when a Cloud virtual-browser Run supplies
    /// authenticated cookies/storage targeting an unverified or revoked domain.
    pub(crate) fn check_start(
        &self,
        params: &Value,
        state_file_domains: &StateFileDomains,
    ) -> Result<TrackedRun, PolicyRefusal> {
        if let Some(run_id) = params["run_id"].as_str() {
            self.check_run_not_revoked(run_id, "run_start")?;
        }
        let personal_browser_host = is_personal_browser_host(params);
        let domains =
            self.check_extracted_sources(params, personal_browser_host, state_file_domains)?;
        Ok(TrackedRun {
            personal_browser_host,
            domains,
            revoked_domain: None,
        })
    }

    fn check_extracted_sources(
        &self,
        params: &Value,
        personal_browser_host: bool,
        state_file_domains: &StateFileDomains,
    ) -> Result<Vec<String>, PolicyRefusal> {
        let extracted = extract_start_sources(params);
        if extracted.is_empty() {
            return Ok(Vec::new());
        }
        let mut all_domains = Vec::new();
        for item in extracted {
            match item {
                ExtractedSource::InvalidPoolSources => {
                    if !personal_browser_host {
                        return Err(PolicyRefusal {
                            key: "session.pool.sources",
                            source_kind: "session_pool_sources".to_owned(),
                            domain: "<undeclared>".to_owned(),
                            reason: RefusalReason::DomainUnverified,
                        });
                    }
                }
                ExtractedSource::Value { key, value } => {
                    let domains = self.check_raw_source(
                        key,
                        value,
                        personal_browser_host,
                        state_file_domains,
                    )?;
                    all_domains.extend(domains);
                }
            }
        }
        Ok(dedup_sorted(all_domains))
    }

    /// Evaluates `run.new_session` `params` for `run_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when opening an authenticated Cloud
    /// virtual-browser Session targeting an unverified or revoked domain, or
    /// any Session on a Run terminated by the revoked-domain kill switch.
    pub(crate) fn check_new_session(
        &self,
        run_id: &str,
        params: &Value,
        state_file_domains: &StateFileDomains,
    ) -> Result<Vec<String>, PolicyRefusal> {
        self.check_run_not_revoked(run_id, "run_session_source")?;
        let tracked = self.runs.get(run_id).cloned().unwrap_or_default();
        match params.get("source") {
            Some(Value::Null) => Ok(Vec::new()),
            Some(raw_source) => self.check_raw_source(
                "session.source",
                raw_source,
                tracked.personal_browser_host,
                state_file_domains,
            ),
            None => {
                if tracked.domains.is_empty() {
                    return Ok(Vec::new());
                }
                self.check_domains("session.source", "run_session_source", &tracked.domains)?;
                Ok(tracked.domains)
            }
        }
    }

    /// Evaluates `run.new_page` for `run_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when `run_id` was terminated by Goodfetch
    /// Cloud's revoked-domain kill switch or carries a revoked domain.
    pub(crate) fn check_new_page(&self, run_id: &str) -> Result<Vec<String>, PolicyRefusal> {
        self.check_run_not_revoked(run_id, "run_new_page")?;
        Ok(self
            .runs
            .get(run_id)
            .map(|run| run.domains.clone())
            .unwrap_or_default())
    }

    /// Evaluates `run.resume` `params` for `run_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when `run_id` was terminated by Goodfetch
    /// Cloud's revoked-domain kill switch, or when `params` introduces an
    /// unverified or revoked Session source.
    pub(crate) fn check_resume(
        &self,
        run_id: &str,
        params: &Value,
        state_file_domains: &StateFileDomains,
    ) -> Result<TrackedRun, PolicyRefusal> {
        self.check_run_not_revoked(run_id, "run_resume")?;
        let tracked = self.runs.get(run_id).cloned().unwrap_or_default();
        let personal_browser_host =
            explicit_browser_host_is_personal(params).unwrap_or(tracked.personal_browser_host);
        let mut domains = tracked.domains;
        let resumed_domains =
            self.check_extracted_sources(params, personal_browser_host, state_file_domains)?;
        domains.extend(resumed_domains);
        Ok(TrackedRun {
            personal_browser_host,
            domains: dedup_sorted(domains),
            revoked_domain: None,
        })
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
        state_file_domains: &StateFileDomains,
    ) -> Result<(String, Vec<String>), PolicyRefusal> {
        let name = params["name"].as_str().unwrap_or_default().to_owned();
        let raw_source = params.get("source").unwrap_or(&Value::Null);
        let domains =
            self.check_raw_source("session.source", raw_source, false, state_file_domains)?;
        Ok((name, domains))
    }

    /// Evaluates `session.add_cookies` `params` on `session_id`.
    ///
    /// Never bypassed for `browser.host.mode = "personal"` because cookies sent
    /// through `session.add_cookies` traverse the Goodfetch Cloud gateway wire.
    /// Validates both `domain` and `url` whenever present and rejects revoked
    /// Sessions or Runs fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when injecting cookies for an unverified or
    /// revoked domain, or into a revoked Session/Run.
    pub(crate) fn check_add_cookies(
        &self,
        session_id: &str,
        params: &Value,
    ) -> Result<Vec<String>, PolicyRefusal> {
        self.check_session_not_revoked(session_id, "session.cookies", "session_add_cookies")?;
        let Some(cookies) = params["cookies"].as_array() else {
            return Ok(Vec::new());
        };
        if cookies.is_empty() {
            return Ok(Vec::new());
        }
        let mut domains = Vec::with_capacity(cookies.len());
        for cookie in cookies {
            let has_domain = cookie.get("domain").is_some_and(|value| !value.is_null());
            let has_url = cookie.get("url").is_some_and(|value| !value.is_null());
            if !has_domain && !has_url {
                return Err(PolicyRefusal {
                    key: "session.cookies",
                    source_kind: "session_add_cookies".to_owned(),
                    domain: "<undeclared>".to_owned(),
                    reason: RefusalReason::DomainUnverified,
                });
            }
            if has_domain {
                let raw = cookie["domain"].as_str().unwrap_or("<undeclared>");
                let normalized = normalize_domain(raw).ok_or_else(|| PolicyRefusal {
                    key: "session.cookies",
                    source_kind: "session_add_cookies".to_owned(),
                    domain: raw.to_owned(),
                    reason: RefusalReason::DomainUnverified,
                })?;
                domains.push(normalized);
            }
            if has_url {
                let raw = cookie["url"].as_str().unwrap_or("<undeclared>");
                let host = extract_url_host(raw).ok_or_else(|| PolicyRefusal {
                    key: "session.cookies",
                    source_kind: "session_add_cookies".to_owned(),
                    domain: "<undeclared>".to_owned(),
                    reason: RefusalReason::DomainUnverified,
                })?;
                domains.push(host);
            }
        }
        let unique = dedup_sorted(domains);
        self.check_domains("session.cookies", "session_add_cookies", &unique)?;
        Ok(unique)
    }

    /// Pre-checks `session.save_identity` on `session_id` before calling the
    /// engine, validating both tracked session domains and any live cookie
    /// domains returned by `session.cookies`.
    ///
    /// Empty `cookie_domains` passes pre-check so `localStorage`-only verified
    /// Sessions can still be verified post-save via `identity.list` (and empty
    /// or unverified saves are rolled back via `identity.delete`).
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when the Session/Run is revoked or carries any
    /// unverified or revoked cookie domain.
    pub(crate) fn check_save_identity_precheck(
        &self,
        session_id: &str,
        cookie_domains: Option<&[String]>,
    ) -> Result<(), PolicyRefusal> {
        self.check_session_not_revoked(session_id, "session.source", "saved_identity")?;
        if let Some(session) = self.sessions.get(session_id)
            && !session.domains.is_empty()
        {
            self.check_domains("session.source", "saved_identity", &session.domains)?;
        }
        if let Some(cookies) = cookie_domains {
            let unique = normalize_domains("session.source", "saved_identity", cookies)?;
            if !unique.is_empty() {
                self.check_domains("session.source", "saved_identity", &unique)?;
            }
        }
        Ok(())
    }

    /// Post-save/post-import commit check for `session.save_identity` (with
    /// `session_id = Some(..)`) and `identity.import` (`session_id = None`),
    /// closing both unverified `localStorage`/bundle domains and mid-flight
    /// TOCTOU revocations.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] when the Session/Run was revoked, `raw_domains`
    /// is empty, or any domain is invalid, unverified, or revoked.
    pub(crate) fn check_saved_identity_commit(
        &self,
        session_id: Option<&str>,
        raw_domains: &[String],
    ) -> Result<Vec<String>, PolicyRefusal> {
        if let Some(sid) = session_id {
            self.check_session_not_revoked(sid, "session.source", "saved_identity")?;
        }
        let unique = normalize_domains("session.source", "saved_identity", raw_domains)?;
        if unique.is_empty() {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: "saved_identity".to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        }
        self.check_domains("session.source", "saved_identity", &unique)?;
        Ok(unique)
    }

    /// Re-checks a Run start or resume under the policy lock before committing
    /// it, closing TOCTOU revocation windows while engine calls were in flight.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] if `run_id` or any of `tracked.domains` was
    /// revoked mid-flight.
    pub(crate) fn check_run_commit(
        &self,
        run_id: &str,
        source_kind: &str,
        tracked: &TrackedRun,
    ) -> Result<(), PolicyRefusal> {
        self.check_run_not_revoked(run_id, source_kind)?;
        if !tracked.domains.is_empty() {
            self.check_domains("session.source", source_kind, &tracked.domains)?;
        }
        Ok(())
    }

    /// Re-checks a newly opened Session (`run.new_session` / `run.new_page`)
    /// under the policy lock before committing it.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] if `run_id` or any of `domains` was revoked
    /// mid-flight.
    pub(crate) fn check_session_commit(
        &self,
        run_id: &str,
        source_kind: &str,
        domains: &[String],
    ) -> Result<(), PolicyRefusal> {
        self.check_run_not_revoked(run_id, source_kind)?;
        if !domains.is_empty() {
            self.check_domains("session.source", source_kind, domains)?;
        }
        Ok(())
    }

    /// Re-checks `session.add_cookies` under the policy lock before recording
    /// its domains.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyRefusal`] if `session_id`, its owning Run, or any of
    /// `domains` was revoked mid-flight.
    pub(crate) fn check_add_cookies_commit(
        &self,
        session_id: &str,
        domains: &[String],
    ) -> Result<(), PolicyRefusal> {
        self.check_session_not_revoked(session_id, "session.cookies", "session_add_cookies")?;
        if !domains.is_empty() {
            self.check_domains("session.cookies", "session_add_cookies", domains)?;
        }
        Ok(())
    }

    /// Records a Run that was revoked mid-flight so future calls fail closed.
    pub(crate) fn record_revoked_run(
        &mut self,
        run_id: String,
        mut tracked: TrackedRun,
        revoked_domain: String,
    ) {
        tracked.revoked_domain = Some(revoked_domain);
        self.runs.insert(run_id, tracked);
    }

    /// Records a Session that was revoked mid-flight while preserving
    /// `session_id -> run_id` routing.
    pub(crate) fn record_revoked_session(
        &mut self,
        session_id: String,
        run_id: String,
        domains: Vec<String>,
        revoked_domain: String,
    ) {
        self.sessions.insert(
            session_id,
            TrackedSession {
                run_id,
                domains: dedup_sorted(domains),
                active: false,
                revoked_domain: Some(revoked_domain),
            },
        );
    }

    /// Marks an existing Session revoked after a mid-flight TOCTOU failure.
    pub(crate) fn mark_session_revoked(&mut self, session_id: &str, revoked_domain: String) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.active = false;
            session.revoked_domain = Some(revoked_domain);
        }
    }

    /// Records a started Run's policy context.
    pub(crate) fn record_run(&mut self, run_id: String, tracked: TrackedRun) {
        self.runs.insert(run_id, tracked);
    }

    /// Updates a resumed Run's policy context, preserving any previously
    /// recorded domains.
    pub(crate) fn record_resumed_run(&mut self, run_id: String, tracked: TrackedRun) {
        match self.runs.get_mut(&run_id) {
            Some(existing) => {
                existing.personal_browser_host = tracked.personal_browser_host;
                existing.domains.extend(tracked.domains);
                existing.domains = dedup_sorted(std::mem::take(&mut existing.domains));
            }
            None => {
                self.runs.insert(run_id, tracked);
            }
        }
    }

    /// Records an active Session for session-to-run routing and Cloud
    /// revocation tracking, propagating any non-empty target domains onto the
    /// owning Run so revoking a domain added via `run.new_session` also revokes
    /// and stops the Run.
    pub(crate) fn record_session(
        &mut self,
        session_id: String,
        run_id: String,
        domains: Vec<String>,
    ) {
        let domains = dedup_sorted(domains);
        if !domains.is_empty()
            && let Some(run) = self.runs.get_mut(&run_id)
        {
            run.domains.extend(domains.iter().cloned());
            run.domains = dedup_sorted(std::mem::take(&mut run.domains));
        }
        self.sessions.insert(
            session_id,
            TrackedSession {
                run_id,
                domains,
                active: true,
                revoked_domain: None,
            },
        );
    }

    /// Records or updates the default Session returned by `run.new_page`,
    /// propagating any non-empty target domains onto the owning Run.
    pub(crate) fn record_default_session(
        &mut self,
        session_id: String,
        run_id: String,
        domains: Vec<String>,
    ) {
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.active = true;
            if !domains.is_empty() {
                session.domains.extend(domains.iter().cloned());
                session.domains = dedup_sorted(std::mem::take(&mut session.domains));
                if let Some(run) = self.runs.get_mut(&session.run_id) {
                    run.domains.extend(domains);
                    run.domains = dedup_sorted(std::mem::take(&mut run.domains));
                }
            }
        } else {
            self.record_session(session_id, run_id, domains);
        }
    }

    /// Returns the Run ID that owns `session_id`, if tracked.
    #[must_use]
    pub(crate) fn run_of_session(&self, session_id: &str) -> Option<&str> {
        self.sessions
            .get(session_id)
            .map(|session| session.run_id.as_str())
    }

    /// Records the owning Run ID for an opened page so `page.*` calls route to
    /// that Run's engine.
    pub(crate) fn record_page(&mut self, page_id: String, run_id: String) {
        self.pages.insert(page_id, run_id);
    }

    /// Returns the Run ID that owns `page_id`, if tracked.
    #[must_use]
    pub(crate) fn run_of_page(&self, page_id: &str) -> Option<&str> {
        self.pages.get(page_id).map(String::as_str)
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

    /// Removes a Saved identity's policy binding when rolled back via
    /// `identity.delete`.
    pub(crate) fn remove_saved_identity(&mut self, name: &str) {
        self.saved_identity_domains.remove(name);
    }

    /// Marks a closed Session inactive while preserving `session_id -> run_id`
    /// routing so follow-up calls like `session.pages` still reach the Run's
    /// owning engine.
    pub(crate) fn mark_session_closed(&mut self, session_id: &str) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.active = false;
        }
    }

    /// Adds `raw_domain` to Goodfetch Cloud's revoked-domain kill switch and
    /// returns every active Cloud virtual-browser authenticated Session and Run
    /// targeting it so the gateway terminates them immediately.
    ///
    /// Revoked Runs and Sessions remain tracked (never removed) so `run.resume`,
    /// `run.new_session`, `run.new_page`, and `session.add_cookies` continue to
    /// fail closed and `session_id -> run_id` routing stays intact.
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
        for (session_id, session) in &mut self.sessions {
            let affected = session.active
                && session
                    .domains
                    .iter()
                    .any(|target| domain_matches(target, &domain));
            if affected {
                session.active = false;
                session.revoked_domain = Some(domain.clone());
                terminated_sessions.push((session_id.clone(), session.run_id.clone()));
            }
        }

        let mut terminated_runs = Vec::new();
        for (run_id, run) in &mut self.runs {
            if run.revoked_domain.is_none()
                && run
                    .domains
                    .iter()
                    .any(|target| domain_matches(target, &domain))
            {
                run.revoked_domain = Some(domain.clone());
                terminated_runs.push(run_id.clone());
            }
        }

        Ok(RevocationImpact {
            domain,
            reason: reason.to_owned(),
            sessions: terminated_sessions,
            runs: terminated_runs,
        })
    }

    fn check_run_not_revoked(&self, run_id: &str, source_kind: &str) -> Result<(), PolicyRefusal> {
        let Some(run) = self.runs.get(run_id) else {
            return Ok(());
        };
        if let Some(revoked) = &run.revoked_domain {
            return Err(PolicyRefusal {
                key: "session.source",
                source_kind: source_kind.to_owned(),
                domain: revoked.clone(),
                reason: RefusalReason::DomainRevoked,
            });
        }
        if !run.domains.is_empty() {
            self.check_domains("session.source", source_kind, &run.domains)?;
        }
        Ok(())
    }

    pub(crate) fn check_session_not_revoked(
        &self,
        session_id: &str,
        key: &'static str,
        source_kind: &str,
    ) -> Result<(), PolicyRefusal> {
        let Some(session) = self.sessions.get(session_id) else {
            return Ok(());
        };
        if let Some(revoked) = &session.revoked_domain {
            return Err(PolicyRefusal {
                key,
                source_kind: source_kind.to_owned(),
                domain: revoked.clone(),
                reason: RefusalReason::DomainRevoked,
            });
        }
        if let Some(run) = self.runs.get(&session.run_id) {
            if let Some(revoked) = &run.revoked_domain {
                return Err(PolicyRefusal {
                    key,
                    source_kind: source_kind.to_owned(),
                    domain: revoked.clone(),
                    reason: RefusalReason::DomainRevoked,
                });
            }
            if !run.domains.is_empty() {
                self.check_domains(key, source_kind, &run.domains)?;
            }
        }
        if !session.domains.is_empty() {
            self.check_domains(key, source_kind, &session.domains)?;
        }
        Ok(())
    }

    fn check_raw_source(
        &self,
        key: &'static str,
        raw_source: &Value,
        personal_browser_host: bool,
        state_file_domains: &StateFileDomains,
    ) -> Result<Vec<String>, PolicyRefusal> {
        let Ok(source) = serde_json::from_value::<SessionSource>(raw_source.clone()) else {
            // Unparsable `session.source` is refused fail-closed on Cloud
            // virtual browsers; let the engine return `setting_invalid` only
            // when running on a personal Browser host without cookie uploads.
            if personal_browser_host {
                return Ok(Vec::new());
            }
            return Err(PolicyRefusal {
                key,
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
                    key,
                    source_kind: "cookie_header".to_owned(),
                    domain: domain.clone(),
                    reason: RefusalReason::DomainUnverified,
                })?;
                self.check_domains(key, "cookie_header", std::slice::from_ref(&normalized))?;
                Ok(vec![normalized])
            }
            SessionSource::StateFile {
                path,
                upload,
                format,
                domains,
                ..
            } => {
                let uploaded_domains = upload
                    .as_deref()
                    .and_then(extract_domains_from_state_file_text);
                let file_domains = path
                    .as_deref()
                    .and_then(|path| state_file_domains.get(path))
                    .map(Vec::as_slice)
                    .or(uploaded_domains.as_deref());
                self.check_state_file(key, *format, domains.as_deref(), file_domains)
            }
            SessionSource::SavedIdentity { name } => self.check_saved_identity(key, name),
            SessionSource::ProfileDirectory { domains, .. }
            | SessionSource::InstalledBrowser { domains, .. }
            | SessionSource::RunningBrowser { domains, .. } => {
                let source_kind = source_kind_name(&source);
                self.check_declared_list(key, source_kind, domains)
            }
            SessionSource::CdpUrl { domains, .. } => {
                let Some(domains) = domains else {
                    return Err(PolicyRefusal {
                        key,
                        source_kind: "cdp_url".to_owned(),
                        domain: "<undeclared>".to_owned(),
                        reason: RefusalReason::DomainUnverified,
                    });
                };
                self.check_declared_list(key, "cdp_url", domains)
            }
        }
    }

    fn check_state_file(
        &self,
        key: &'static str,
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
        let unique = normalize_domains(
            key,
            source_kind,
            declared_domains
                .into_iter()
                .flatten()
                .chain(state_file_domains.into_iter().flatten()),
        )?;
        if unique.is_empty() {
            return Err(PolicyRefusal {
                key,
                source_kind: source_kind.to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        }
        self.check_domains(key, source_kind, &unique)?;
        Ok(unique)
    }

    fn check_saved_identity(
        &self,
        key: &'static str,
        name: &str,
    ) -> Result<Vec<String>, PolicyRefusal> {
        let Some(domains) = self
            .saved_identity_domains
            .get(name)
            .filter(|domains| !domains.is_empty())
        else {
            return Err(PolicyRefusal {
                key,
                source_kind: "saved_identity".to_owned(),
                domain: format!("saved_identity:{name}"),
                reason: RefusalReason::DomainUnverified,
            });
        };
        self.check_domains(key, "saved_identity", domains)?;
        Ok(domains.clone())
    }

    fn check_declared_list(
        &self,
        key: &'static str,
        source_kind: &str,
        domains: &[String],
    ) -> Result<Vec<String>, PolicyRefusal> {
        if domains.is_empty() {
            return Err(PolicyRefusal {
                key,
                source_kind: source_kind.to_owned(),
                domain: "<undeclared>".to_owned(),
                reason: RefusalReason::DomainUnverified,
            });
        }
        let unique = normalize_domains(key, source_kind, domains)?;
        self.check_domains(key, source_kind, &unique)?;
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

fn normalize_domains<'a>(
    key: &'static str,
    source_kind: &str,
    raw_domains: impl IntoIterator<Item = &'a String>,
) -> Result<Vec<String>, PolicyRefusal> {
    let iter = raw_domains.into_iter();
    let mut normalized = Vec::with_capacity(iter.size_hint().0);
    for raw in iter {
        let domain = normalize_domain(raw).ok_or_else(|| PolicyRefusal {
            key,
            source_kind: source_kind.to_owned(),
            domain: raw.clone(),
            reason: RefusalReason::DomainUnverified,
        })?;
        normalized.push(domain);
    }
    Ok(dedup_sorted(normalized))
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

#[cfg(test)]
mod tests;
