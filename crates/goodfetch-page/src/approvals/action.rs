//! Pending approval actions and domain-widening helpers (ADRs 0056 and 0092).

use std::collections::BTreeSet;

use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::{EngineStep, PauseOrigin, RunId};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::session_source::{SessionSource, StateFileFormat};
use serde_json::{Map, Value, json};

use super::normalize_domain;

/// (ADRs 0056 and 0092; ticket #1079).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalAnswerKind {
    /// General login import, borrow, save, delete, or export approval (`approve`).
    Approve,
    /// Widening a bound Session source's `domains` (`add_domain`).
    AddDomain,
    /// Approving a login re-import during recovery (`approve_reimport`).
    ApproveReimport,
}

impl ApprovalAnswerKind {
    pub(super) const fn wire_name(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::AddDomain => "add_domain",
            Self::ApproveReimport => "approve_reimport",
        }
    }
}

/// Computes newly added domains when overwriting an existing Saved identity
/// with a wider domain set (ADR 0056; #745/#1079).
pub(crate) fn widened_identity_domains(existing: &[String], next: &[String]) -> Vec<String> {
    if existing.is_empty() || existing.iter().any(|d| d.trim() == "*") {
        return Vec::new();
    }
    let existing_set: BTreeSet<String> = existing
        .iter()
        .filter_map(|d| normalize_domain(d))
        .collect();
    let mut added = BTreeSet::new();
    for domain in next {
        if domain.trim() == "*" {
            added.insert("*".to_owned());
        } else if let Some(normalized) = normalize_domain(domain)
            && !existing_set.contains(&normalized)
        {
            added.insert(normalized);
        }
    }
    added.into_iter().collect()
}

/// What a pending Human pause is asking a person to approve (ADRs 0056 and 0092;
/// tickets #745 and #1079).
#[derive(Clone, Debug)]
pub(crate) enum ApprovalAction {
    /// Navigating a bound Session's page to an unlisted registrable domain.
    NavigateUnlistedDomain {
        session_id: SessionId,
        page_id: PageId,
        source_kind: &'static str,
        domain: String,
        url: String,
        allowed: Vec<String>,
    },
    /// Importing a login from a Session source into a Session or Saved identity.
    ImportLogin {
        source_kind: &'static str,
        domains: Vec<String>,
        target: String,
        added_domains: Vec<String>,
    },
    /// Re-importing a Session's login from its source during login recovery.
    ReimportLogin {
        session_id: SessionId,
        page_id: Option<PageId>,
        source_kind: &'static str,
        domains: Vec<String>,
        target: String,
    },
    /// Borrowing a browser login (`running_browser`, `cdp_url`, or `client_browser`).
    BorrowLogin {
        source_kind: &'static str,
        domains: Vec<String>,
        target: String,
    },
    /// Saving a live Session's cookies and storage as a Saved identity.
    SaveIdentity {
        session_id: SessionId,
        name: String,
        domains: Vec<String>,
        added_domains: Vec<String>,
    },
    /// Deleting a Saved identity from the per-major store.
    DeleteIdentity { name: String, domains: Vec<String> },
    /// Exporting a Saved identity to an encrypted session bundle.
    ExportIdentity { name: String, domains: Vec<String> },
}

impl ApprovalAction {
    /// Short machine-readable action tag.
    pub(crate) const fn kind_name(&self) -> &'static str {
        match self {
            Self::NavigateUnlistedDomain { .. } => "navigate_unlisted_domain",
            Self::ImportLogin { .. } => "import_login",
            Self::ReimportLogin { .. } => "reimport_login",
            Self::BorrowLogin { .. } => "borrow_login",
            Self::SaveIdentity { .. } => "save_identity",
            Self::DeleteIdentity { .. } => "delete_identity",
            Self::ExportIdentity { .. } => "export_identity",
        }
    }

    /// Which positive `human_pause.answer` choice resolves this approval pause.
    pub(crate) const fn expected_answer(&self) -> ApprovalAnswerKind {
        match self {
            Self::NavigateUnlistedDomain { .. } => ApprovalAnswerKind::AddDomain,
            Self::ReimportLogin { .. } => ApprovalAnswerKind::ApproveReimport,
            Self::ImportLogin { .. }
            | Self::BorrowLogin { .. }
            | Self::SaveIdentity { .. }
            | Self::DeleteIdentity { .. }
            | Self::ExportIdentity { .. } => ApprovalAnswerKind::Approve,
        }
    }

    /// Whether approving this pause widens a source's or Saved identity's `domains`.
    pub(crate) fn widens_domains(&self) -> bool {
        match self {
            Self::NavigateUnlistedDomain { .. } => true,
            Self::ImportLogin { added_domains, .. } | Self::SaveIdentity { added_domains, .. } => {
                !added_domains.is_empty()
            }
            Self::ReimportLogin { .. }
            | Self::BorrowLogin { .. }
            | Self::DeleteIdentity { .. }
            | Self::ExportIdentity { .. } => false,
        }
    }

    /// The `PauseOrigin` recorded on the `human_pause` item and `run.progress`.
    pub(super) const fn pause_origin(&self) -> PauseOrigin {
        match self {
            Self::ReimportLogin { .. } => PauseOrigin::Engine {
                step: EngineStep::LoginRecovery,
            },
            _ => PauseOrigin::Engine {
                step: EngineStep::Approval,
            },
        }
    }

    /// Plain-English description of what would happen if approved.
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::NavigateUnlistedDomain {
                session_id,
                source_kind,
                domain,
                allowed,
                ..
            } => format!(
                "Allow navigating `{source_kind}` Session `{}` to unlisted domain `{domain}` (currently bound to: {})",
                session_id.0,
                format_domains(allowed),
            ),
            Self::ImportLogin {
                source_kind,
                domains,
                target,
                added_domains,
            } => {
                if added_domains.is_empty() {
                    format!(
                        "Allow importing login from `{source_kind}` into {target} (domains: {})",
                        format_domains(domains),
                    )
                } else {
                    format!(
                        "Allow importing login from `{source_kind}` into {target} (domains: {}; widens domains with: {})",
                        format_domains(domains),
                        format_domains(added_domains),
                    )
                }
            }
            Self::ReimportLogin {
                source_kind,
                domains,
                target,
                ..
            } => format!(
                "Allow re-importing login from `{source_kind}` into {target} (domains: {})",
                format_domains(domains),
            ),
            Self::BorrowLogin {
                source_kind,
                domains,
                target,
            } => format!(
                "Allow borrowing browser login via `{source_kind}` for {target} (domains: {})",
                format_domains(domains),
            ),
            Self::SaveIdentity {
                session_id,
                name,
                domains,
                added_domains,
            } => {
                if added_domains.is_empty() {
                    format!(
                        "Allow saving Session `{}` as Saved identity `{name}` (domains: {})",
                        session_id.0,
                        format_domains(domains),
                    )
                } else {
                    format!(
                        "Allow saving Session `{}` as Saved identity `{name}` (domains: {}; widens domains with: {})",
                        session_id.0,
                        format_domains(domains),
                        format_domains(added_domains),
                    )
                }
            }
            Self::DeleteIdentity { name, domains } => format!(
                "Allow deleting Saved identity `{name}` from this Product major's store (domains: {})",
                format_domains(domains),
            ),
            Self::ExportIdentity { name, domains } => format!(
                "Allow exporting Saved identity `{name}` as an encrypted session bundle (domains: {})",
                format_domains(domains),
            ),
        }
    }

    /// Structured details included on the `human_pause` `NeedsYouItem`.
    pub(super) fn details(
        &self,
        operation: &'static str,
        actor: &str,
        since: std::time::SystemTime,
        deadline: Option<std::time::SystemTime>,
    ) -> Map<String, Value> {
        let mut map = Map::new();
        let summary = self.summary();
        map.insert("action".to_owned(), json!(self.kind_name()));
        map.insert("operation".to_owned(), json!(operation));
        map.insert("reason".to_owned(), json!(summary));
        map.insert("what_would_happen".to_owned(), json!(summary));
        map.insert("actor".to_owned(), json!(actor));
        map.insert("raised_by".to_owned(), json!(self.pause_origin()));
        if let Ok(since_rfc3339) = point_in_time::to_rfc3339(since) {
            map.insert("since".to_owned(), Value::String(since_rfc3339));
        }
        if let Some(deadline_at) = deadline
            && let Ok(deadline_rfc3339) = point_in_time::to_rfc3339(deadline_at)
        {
            map.insert("deadline".to_owned(), Value::String(deadline_rfc3339));
        }
        if self.widens_domains() {
            map.insert("widens_domains".to_owned(), json!(true));
        }
        match self {
            Self::NavigateUnlistedDomain {
                session_id,
                page_id,
                source_kind,
                domain,
                url,
                allowed,
            } => {
                map.insert("session".to_owned(), json!(session_id.0));
                map.insert("page".to_owned(), json!(page_id.0));
                map.insert("session_id".to_owned(), json!(session_id.0));
                map.insert("page_id".to_owned(), json!(page_id.0));
                map.insert("source_kind".to_owned(), json!(source_kind));
                map.insert("target_domain".to_owned(), json!(domain));
                map.insert("url".to_owned(), json!(url));
                map.insert("domains".to_owned(), json!(allowed));
            }
            Self::ImportLogin {
                source_kind,
                domains,
                target,
                added_domains,
            } => {
                map.insert("source_kind".to_owned(), json!(source_kind));
                map.insert("domains".to_owned(), json!(domains));
                map.insert("target".to_owned(), json!(target));
                if !added_domains.is_empty() {
                    map.insert("added_domains".to_owned(), json!(added_domains));
                }
            }
            Self::ReimportLogin {
                session_id,
                page_id,
                source_kind,
                domains,
                target,
            } => {
                map.insert("session".to_owned(), json!(session_id.0));
                map.insert("session_id".to_owned(), json!(session_id.0));
                if let Some(page_id) = page_id {
                    map.insert("page".to_owned(), json!(page_id.0));
                    map.insert("page_id".to_owned(), json!(page_id.0));
                }
                map.insert("source_kind".to_owned(), json!(source_kind));
                map.insert("domains".to_owned(), json!(domains));
                map.insert("target".to_owned(), json!(target));
            }
            Self::BorrowLogin {
                source_kind,
                domains,
                target,
            } => {
                map.insert("source_kind".to_owned(), json!(source_kind));
                map.insert("domains".to_owned(), json!(domains));
                map.insert("target".to_owned(), json!(target));
            }
            Self::SaveIdentity {
                session_id,
                name,
                domains,
                added_domains,
            } => {
                map.insert("session".to_owned(), json!(session_id.0));
                map.insert("session_id".to_owned(), json!(session_id.0));
                map.insert("identity_name".to_owned(), json!(name));
                map.insert("domains".to_owned(), json!(domains));
                if !added_domains.is_empty() {
                    map.insert("added_domains".to_owned(), json!(added_domains));
                }
            }
            Self::DeleteIdentity { name, domains } | Self::ExportIdentity { name, domains } => {
                map.insert("identity_name".to_owned(), json!(name));
                map.insert("domains".to_owned(), json!(domains));
            }
        }
        map
    }

    pub(super) fn session_and_page(&self) -> (String, String) {
        match self {
            Self::NavigateUnlistedDomain {
                session_id,
                page_id,
                ..
            } => (session_id.0.clone(), page_id.0.clone()),
            Self::ReimportLogin {
                session_id,
                page_id,
                ..
            } => (
                session_id.0.clone(),
                page_id.as_ref().map_or_else(String::new, |p| p.0.clone()),
            ),
            Self::SaveIdentity { session_id, .. } => (session_id.0.clone(), String::new()),
            Self::ImportLogin { .. }
            | Self::BorrowLogin { .. }
            | Self::DeleteIdentity { .. }
            | Self::ExportIdentity { .. } => (String::new(), String::new()),
        }
    }

    pub(super) fn page_id(&self) -> Option<PageId> {
        match self {
            Self::NavigateUnlistedDomain { page_id, .. } => Some(page_id.clone()),
            Self::ReimportLogin { page_id, .. } => page_id.clone(),
            _ => None,
        }
    }
}

fn format_domains(domains: &[String]) -> String {
    if domains.is_empty() {
        "none specified".to_owned()
    } else {
        domains.join(", ")
    }
}

/// Extracts the affected domains to show a person before approving `source`
/// (ADR 0056). Never reads files from disk and never resolves or decrypts
/// Secrets: for an uploaded clear-text `state_file` without explicit `domains`,
/// inspects the in-memory upload alone.
pub(crate) fn source_approval_domains(source: &SessionSource) -> Vec<String> {
    match source {
        SessionSource::CookieHeader { domain, .. } => {
            normalize_domain(domain).into_iter().collect()
        }
        SessionSource::StateFile {
            upload,
            format,
            domains,
            ..
        } => {
            if let Some(explicit) = domains.as_ref().filter(|d| !d.is_empty()) {
                return normalize_approval_domains(explicit);
            }
            let Some(body) = upload.as_deref() else {
                return Vec::new();
            };
            if body.len() > crate::state_import::MAX_STATE_FILE_BYTES {
                return Vec::new();
            }
            let bytes = body.as_bytes();
            let effective = format.unwrap_or_else(|| crate::state_import::detect_format(bytes));
            let parsed = match effective {
                StateFileFormat::StorageState => {
                    crate::state_import::parse_storage_state(bytes).ok()
                }
                StateFileFormat::CookiesTxt => crate::state_import::parse_cookies_txt(bytes).ok(),
                StateFileFormat::CdpCookies => crate::state_import::parse_cdp_cookies(bytes).ok(),
                StateFileFormat::SessionExport => None,
            };
            let Some(state) = parsed else {
                return Vec::new();
            };
            imported_state_domains(&state)
        }
        other => normalize_approval_domains(other.domains()),
    }
}

fn normalize_approval_domain(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    if trimmed == "*" {
        return Some("*".to_owned());
    }
    normalize_domain(trimmed)
}

fn normalize_approval_domains(domains: &[String]) -> Vec<String> {
    domains
        .iter()
        .filter_map(|domain| normalize_approval_domain(domain))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn imported_state_domains(state: &crate::state_import::ImportedState) -> Vec<String> {
    let mut set = BTreeSet::new();
    for cookie in &state.cookies {
        if let Some(normalized) = normalize_domain(&cookie.domain) {
            set.insert(normalized);
        }
    }
    for origin in &state.origins {
        if let Ok(url) = url::Url::parse(&origin.origin)
            && let Some(host) = url.host_str()
            && let Some(normalized) = normalize_domain(host)
        {
            set.insert(normalized);
        }
    }
    set.into_iter().collect()
}

/// Whether `source` requires a person's approval when opened by a Client
/// acting for a model or a Recipe run (ADR 0056): imports and borrows set by
/// the Run, Recipe, or a model's project configuration wait; sources already
/// pre-configured in Operator policy or user configuration do not.
pub(crate) fn source_requires_approval(
    source: &SessionSource,
    layer: SettingsLayer,
    acting_for_model: bool,
    is_recipe_run: bool,
) -> bool {
    if !(acting_for_model || is_recipe_run) {
        return false;
    }
    if matches!(
        layer,
        SettingsLayer::OperatorPolicy | SettingsLayer::UserConfiguration
    ) {
        return false;
    }
    matches!(
        source,
        SessionSource::StateFile { .. }
            | SessionSource::CookieHeader { .. }
            | SessionSource::InstalledBrowser { .. }
            | SessionSource::ProfileDirectory { .. }
            | SessionSource::RunningBrowser { .. }
            | SessionSource::CdpUrl { .. }
    )
}

/// Builds the [`ApprovalAction`] for opening a Session from `source`.
pub(crate) fn approval_action_for_source(source: &SessionSource, run_id: &RunId) -> ApprovalAction {
    let target = format!("Run `{}`", run_id.as_str());
    let domains = source_approval_domains(source);
    match source {
        SessionSource::RunningBrowser { .. } | SessionSource::CdpUrl { .. } => {
            ApprovalAction::BorrowLogin {
                source_kind: source.kind(),
                domains,
                target,
            }
        }
        _ => ApprovalAction::ImportLogin {
            source_kind: source.kind(),
            domains,
            target,
            added_domains: Vec::new(),
        },
    }
}
