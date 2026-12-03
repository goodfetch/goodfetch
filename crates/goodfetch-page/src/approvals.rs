//! Source domain bounds and Human pause approval gates (ADRs 0056 and 0092;
//! ticket #745).
//!
//! - [`SourceDomains`] holds the registrable domains parsed once when a
//!   Session opens from a bound source (`running_browser`, `profile_directory`,
//!   or `cdp_url` naming `domains`). Step 3 of the interception pipeline checks
//!   top-level navigations and new tabs against it: for the person's own code
//!   an unlisted domain fails immediately with `domain_not_allowed`, and for a
//!   Client acting for a model or a Recipe run it raises a Human pause asking
//!   a person to approve widening the Session's domains.
//! - [`Approvals`] tracks every pending Human pause waiting for a person's
//!   approval (unlisted domain navigation, or a model's / Recipe's login
//!   import, borrow, save, deletion, or export), publishes each as an
//!   `human_pause` "Needs you" item (and as a `run.progress` Human
//!   pause whenever inside a Run), and resolves it when a person calls
//!   `human_pause.answer`, `needs_you.answer_approval`, or `page.pause_answer`.
//!   `session.recovery.human_pause: false` never skips these approvals, which
//!   wait under `timeout.human_pause`.
//!
//! Size: `SourceDomains`, `ApprovalAction`, the `Approvals` pending table, its
//! "Needs you" source, and its Audit log helpers share the single login-approval
//! boundary and domain-widening policy in one module.
#![expect(
    clippy::disallowed_types,
    reason = "AtomicU64 generates approval IDs outside loom tests (ADR 0060)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use goodfetch_engine::audit::Origin;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::needs_you::{Answering, Changes, NeedsYouSource, Primitives, SourceContext};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError, EngineContext, host_name};
use goodfetch_protocol::audit::{Actor, HUMAN_PAUSE_ENDED};
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::connection::{CancelledBy, ClosedValue, WaitedFor};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::needs_you::NeedsYouItem;
use goodfetch_protocol::page::pause::{
    ApprovalAnswered, HUMAN_PAUSE_ANSWER, HUMAN_PAUSE_DECLINED, HUMAN_PAUSE_KIND,
    HumanPauseAnswerChoice, HumanPauseAnswered, HumanPauseDeclinedDetails, PagePauseAnswered,
    PauseAnswer,
};
use goodfetch_protocol::page::session::{
    DOMAIN_NOT_ALLOWED, DomainNotAllowedDetails, SESSION_SOURCE_DOMAINS_WIDENED,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin, RunId};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_HUMAN_PAUSE};
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::browser_run::BrowserRun;
use crate::errors::cancelled;
use crate::sync::Mutex;

/// The registrable domains a Session source binds top-level navigation to
/// (ADRs 0056 and 0117; ticket #745), parsed once when the Session opens.
pub(crate) struct SourceDomains {
    source_kind: &'static str,
    requires_human_approval: bool,
    allowed: Mutex<BTreeSet<String>>,
}

impl SourceDomains {
    /// Builds navigation domain bounds for `source` when its kind binds
    /// top-level navigations (`running_browser`, `profile_directory`, or
    /// `cdp_url` naming `domains`).
    pub(crate) fn for_navigation(
        source: &SessionSource,
        requires_human_approval: bool,
    ) -> Option<Self> {
        let domains: &[String] = match source {
            SessionSource::RunningBrowser { domains, .. }
            | SessionSource::ProfileDirectory { domains, .. }
            | SessionSource::CdpUrl {
                domains: Some(domains),
                ..
            } => domains,
            _ => return None,
        };
        let mut allowed = BTreeSet::new();
        for domain in domains {
            if domain == "*" {
                allowed.insert("*".to_owned());
            } else if let Some(normalized) = normalize_domain(domain) {
                allowed.insert(normalized);
            }
        }
        Some(Self {
            source_kind: source.kind(),
            requires_human_approval,
            allowed: Mutex::new(allowed),
        })
    }

    /// The `session.source` kind that created these bounds.
    pub(crate) const fn source_kind(&self) -> &'static str {
        self.source_kind
    }

    /// Whether an unlisted navigation raises a Human pause (model or Recipe
    /// run) rather than failing immediately with `domain_not_allowed`.
    pub(crate) const fn requires_human_approval(&self) -> bool {
        self.requires_human_approval
    }

    /// Checks whether a top-level navigation to `url` falls within the allowed
    /// registrable domains; non-HTTP(S) URLs (such as `about:blank`) are left
    /// to normal egress rules.
    ///
    /// # Errors
    ///
    /// Returns the unlisted registrable domain when `url` is outside `allowed`.
    pub(crate) fn check_url(&self, url: &str) -> Result<(), String> {
        let Ok(parsed) = url::Url::parse(url) else {
            return Ok(());
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return Ok(());
        }
        let domain = match parsed.host() {
            Some(url::Host::Domain(host)) => {
                let Some(normalized) = normalize_domain(host) else {
                    return Ok(());
                };
                normalized
            }
            Some(url::Host::Ipv4(address)) => address.to_string(),
            Some(url::Host::Ipv6(address)) => address.to_string(),
            None => return Ok(()),
        };
        let allowed = self.allowed.lock();
        if allowed.contains("*") || allowed.contains(&domain) {
            Ok(())
        } else {
            Err(domain)
        }
    }

    /// Checks whether a cookie or storage domain (with or without a leading
    /// `.`) falls within the allowed registrable domains (ADR 0092; #746).
    ///
    /// # Errors
    ///
    /// Returns the unlisted registrable domain when `domain` is outside `allowed`.
    pub(crate) fn check_domain(&self, domain: &str) -> Result<(), String> {
        let trimmed = domain.trim_start_matches('.');
        let Some(normalized) = normalize_domain(trimmed) else {
            return Err(trimmed.to_owned());
        };
        let allowed = self.allowed.lock();
        if allowed.contains("*") || allowed.contains(&normalized) {
            Ok(())
        } else {
            Err(normalized)
        }
    }

    /// Adds a person-approved registrable domain (or `*`) to this live
    /// Session's bounds.
    pub(crate) fn allow_domain(&self, domain: &str) {
        if domain == "*" {
            self.allowed.lock().insert("*".to_owned());
        } else if let Some(normalized) = normalize_domain(domain) {
            self.allowed.lock().insert(normalized);
        }
    }

    /// Snapshot of currently allowed registrable domains, sorted.
    pub(crate) fn allowed_list(&self) -> Vec<String> {
        self.allowed.lock().iter().cloned().collect()
    }

    /// Builds the `domain_not_allowed` refusal for the person's own code.
    pub(crate) fn refused_error(&self, domain: &str, url: Option<&str>) -> CallError {
        let allowed = self.allowed_list();
        let allowed_display = if allowed.is_empty() {
            "none".to_owned()
        } else {
            allowed.join(", ")
        };
        CallError::new(
            &DOMAIN_NOT_ALLOWED,
            format!(
                "Navigation to `{domain}` is outside the `{}` source's allowed domains ({allowed_display}).",
                self.source_kind
            ),
            &DomainNotAllowedDetails {
                domain: domain.to_owned(),
                allowed,
                source: self.source_kind.to_owned(),
                url: url.map(str::to_owned),
                fix: format!(
                    "Add `{domain}` to `session.source.domains` if this Session should reach it."
                ),
            },
        )
    }
}

/// Normalizes a domain string to its lowercase registrable domain (ADR 0117).
fn normalize_domain(domain: &str) -> Option<String> {
    let key = host_name::key(domain)?;
    Some(host_name::registrable(&key).unwrap_or(&key).to_owned())
}

/// Which positive `human_pause.answer` choice resolves a pending approval pause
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
    const fn wire_name(self) -> &'static str {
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
    if existing.is_empty() || existing.iter().any(|d| d == "*") {
        return Vec::new();
    }
    let existing_set: BTreeSet<String> = existing
        .iter()
        .filter_map(|d| normalize_domain(d))
        .collect();
    let mut added = BTreeSet::new();
    for domain in next {
        if domain == "*" {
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
    const fn pause_origin(&self) -> PauseOrigin {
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
    fn details(
        &self,
        actor: &str,
        since: std::time::SystemTime,
        deadline: Option<std::time::SystemTime>,
    ) -> Map<String, Value> {
        let mut map = Map::new();
        let summary = self.summary();
        map.insert("action".to_owned(), json!(self.kind_name()));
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

    fn session_and_page(&self) -> (String, String) {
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

    fn page_id(&self) -> Option<PageId> {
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

/// Parameters for waiting on a person's approval.
pub(crate) struct ApprovalWait<'a> {
    pub(crate) action: ApprovalAction,
    pub(crate) actor: String,
    pub(crate) run: Option<&'a BrowserRun>,
    pub(crate) engine: &'a EngineContext,
    pub(crate) cancellation: CancellationToken,
}

struct ApprovalDecision {
    approved: bool,
    person: String,
    note: Option<String>,
}

struct PendingApproval {
    item: NeedsYouItem,
    page_id: Option<PageId>,
    expected: ApprovalAnswerKind,
    tx: Option<oneshot::Sender<ApprovalDecision>>,
}

struct ApprovalsShared {
    next_id: AtomicU64,
    pending: Mutex<BTreeMap<String, PendingApproval>>,
    changed: watch::Sender<u64>,
}

impl Default for ApprovalsShared {
    fn default() -> Self {
        let (changed, _) = watch::channel(0u64);
        Self {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(BTreeMap::new()),
            changed,
        }
    }
}

/// Shared registry of pending Human pause approvals across all Sessions,
/// pages, and `identity.*` operations (ADR 0056; ticket #745).
#[derive(Clone, Default)]
pub(crate) struct Approvals(Arc<ApprovalsShared>);

impl Approvals {
    /// Registers this approval table as a "Needs you" source so every pending
    /// approval appears in `needs_you.list` and emits `needs_you.changed`.
    pub(crate) fn needs_you_source(&self) -> NeedsYouSource {
        NeedsYouSource::new(ApprovalNeedsYou(Arc::clone(&self.0)))
    }

    /// Waits for a person to approve or decline `params.action` under
    /// `timeout.human_pause`, never skipped by `session.recovery.human_pause: false`.
    pub(crate) async fn wait_for_approval(
        &self,
        params: ApprovalWait<'_>,
    ) -> Result<String, CallError> {
        let ApprovalWait {
            action,
            actor,
            run,
            engine,
            cancellation,
        } = params;
        let clock = engine.clock();
        let since = clock.point_in_time();
        let started = clock.now();
        let deadline = approval_deadline(run, engine).await;
        let deadline_at = deadline.as_ref().map(|limit| since + limit.duration());

        let seq = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("approval-{seq}");
        let summary = action.summary();
        let page_id = action.page_id();
        let expected = action.expected_answer();
        let raised_by = action.pause_origin();
        let (session_name, page_name) = action.session_and_page();
        let run_id = run.map(|r| r.identity.id().clone());

        let item = NeedsYouItem {
            id: id.clone(),
            kind: HUMAN_PAUSE_KIND.to_owned(),
            since,
            run: run_id.clone(),
            schedule: None,
            summary: summary.clone(),
            actions: vec![HUMAN_PAUSE_ANSWER.name.to_owned()],
            details: action.details(&actor, since, deadline_at),
        };

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.0.pending.lock();
            pending.insert(
                id.clone(),
                PendingApproval {
                    item,
                    page_id,
                    expected,
                    tx: Some(tx),
                },
            );
        }
        self.notify_changed();

        let _guard = ApprovalGuard {
            shared: Arc::clone(&self.0),
            id: id.clone(),
        };
        let _progress_held = run.map(|r| {
            r.progress.pause(HumanPause {
                session: session_name,
                page: page_name,
                reason: Some(summary.clone()),
                until: None,
                raised_by,
                since,
                deadline: deadline_at,
            })
        });

        let mut timer = std::pin::pin!(async {
            if let Some(limit) = &deadline {
                clock.sleep(limit.duration()).await;
            } else {
                std::future::pending::<()>().await;
            }
        });

        let decision = tokio::select! {
            biased;
            res = rx => res.map_err(|_| cancelled(CancelledBy::Program, ClosedValue::Session))?,
            () = cancellation.cancelled() => {
                return Err(cancelled(CancelledBy::Program, ClosedValue::Session));
            }
            () = &mut timer => {
                let elapsed = clock.now() - started;
                let limit = deadline
                    .as_ref()
                    .expect("invariant: timer fired only when deadline is Some");
                return Err(limit.exceeded(WaitedFor::ANSWER, elapsed));
            }
        };

        record_approval_audit(
            engine,
            run_id,
            &action,
            &decision.person,
            decision.approved,
            decision.note.as_deref(),
        )
        .await;

        if decision.approved {
            Ok(decision.person)
        } else {
            Err(declined_error(Some(decision.person), decision.note))
        }
    }

    /// Delivers a person's `human_pause.answer` to a pending approval pause
    /// `id`, if one is waiting under that ID. Returns `None` when `id` is not
    /// in this table so the caller can look elsewhere.
    ///
    /// Note: when `#1138` / `#1143` add passkey step-up (`step_up_required`),
    /// an answer whose pending approval has `widens_domains` will require
    /// step-up on a Daemon with accounts before resolving.
    pub(crate) fn answer_human_pause(
        &self,
        id: &str,
        choice: HumanPauseAnswerChoice,
        person: String,
        note: Option<String>,
    ) -> Option<Result<HumanPauseAnswered, CallError>> {
        let expected = {
            let pending = self.0.pending.lock();
            pending.get(id).map(|entry| entry.expected)
        }?;
        let approve = match (choice, expected) {
            (HumanPauseAnswerChoice::Decline, _) => false,
            (HumanPauseAnswerChoice::Approve, ApprovalAnswerKind::Approve)
            | (HumanPauseAnswerChoice::AddDomain, ApprovalAnswerKind::AddDomain)
            | (HumanPauseAnswerChoice::ApproveReimport, ApprovalAnswerKind::ApproveReimport) => {
                true
            }
            _ => {
                return Some(Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "Human pause `{id}` expects `{}` or `decline`",
                        expected.wire_name()
                    ),
                )));
            }
        };
        let answered = self.answer(id, approve, person, note);
        if answered.accepted {
            Some(Ok(HumanPauseAnswered {
                pause: id.to_owned(),
                accepted: true,
                persisted_domain: None,
            }))
        } else {
            Some(Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                answered
                    .reason
                    .unwrap_or_else(|| format!("Human pause `{id}` already ended")),
            )))
        }
    }

    /// Delivers a person's answer to the pending approval `id`.
    pub(crate) fn answer(
        &self,
        id: &str,
        approve: bool,
        person: String,
        note: Option<String>,
    ) -> ApprovalAnswered {
        let entry = {
            let mut pending = self.0.pending.lock();
            pending.remove(id)
        };
        let Some(mut entry) = entry else {
            return ApprovalAnswered {
                accepted: false,
                reason: Some(format!("no pending approval `{id}` is waiting")),
            };
        };
        self.notify_changed();
        let Some(tx) = entry.tx.take() else {
            return ApprovalAnswered {
                accepted: false,
                reason: Some(format!("approval `{id}` was already answered")),
            };
        };
        if tx
            .send(ApprovalDecision {
                approved: approve,
                person,
                note,
            })
            .is_err()
        {
            return ApprovalAnswered {
                accepted: false,
                reason: Some("the waiting approval already ended".to_owned()),
            };
        }
        ApprovalAnswered {
            accepted: true,
            reason: None,
        }
    }

    /// Delivers a `page.pause_answer` to an approval waiting on `page_id`, if
    /// any. Returns `None` when no approval is pending on `page_id` so the
    /// caller can fall through to `ActivePauses`.
    pub(crate) fn answer_for_page(
        &self,
        page_id: &PageId,
        answer: PauseAnswer,
        person: String,
        note: Option<String>,
    ) -> Option<PagePauseAnswered> {
        let id = {
            let pending = self.0.pending.lock();
            pending
                .iter()
                .find(|(_, entry)| entry.page_id.as_ref() == Some(page_id) && entry.tx.is_some())
                .map(|(id, _)| id.clone())
        }?;
        let approve = !matches!(answer, PauseAnswer::Decline);
        let answered = self.answer(&id, approve, person, note);
        Some(PagePauseAnswered {
            accepted: answered.accepted,
            reason: answered.reason,
        })
    }

    fn notify_changed(&self) {
        self.0.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

struct ApprovalGuard {
    shared: Arc<ApprovalsShared>,
    id: String,
}

impl Drop for ApprovalGuard {
    fn drop(&mut self) {
        let removed = {
            let mut pending = self.shared.pending.lock();
            pending.remove(&self.id).is_some()
        };
        if removed {
            self.shared.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
    }
}

struct ApprovalNeedsYou(Arc<ApprovalsShared>);

impl Primitives for ApprovalNeedsYou {
    fn dismissable(&self) -> bool {
        false
    }

    fn items<'a>(
        &'a self,
        _context: &'a SourceContext,
    ) -> Answering<'a, Result<Vec<NeedsYouItem>, goodfetch_engine::needs_you::SourceError>> {
        let items = {
            let pending = self.0.pending.lock();
            pending
                .values()
                .map(|entry| entry.item.clone())
                .collect::<Vec<_>>()
        };
        Box::pin(async move { Ok(items) })
    }

    fn changes(&self, _context: &SourceContext) -> Changes {
        Changes::of(self.0.changed.subscribe())
    }
}

/// Resolves `timeout.human_pause` (ignoring `session.recovery.human_pause`).
async fn approval_deadline(run: Option<&BrowserRun>, engine: &EngineContext) -> Option<Deadline> {
    if let Some(run) = run {
        let Some(resolved) = run.identity.settings().map(RunSettings::resolved) else {
            return Some(Deadline::declared(&TIMEOUT_HUMAN_PAUSE));
        };
        if let Some(effective) = resolved.effective(&TIMEOUT_HUMAN_PAUSE) {
            if effective.value.is_null() {
                return None;
            }
            return Deadline::of(resolved, &TIMEOUT_HUMAN_PAUSE);
        }
        return Some(Deadline::declared(&TIMEOUT_HUMAN_PAUSE));
    }
    let snapshot = engine.settings().snapshot().await;
    let Ok(resolved) = snapshot.resolved() else {
        return Some(Deadline::declared(&TIMEOUT_HUMAN_PAUSE));
    };
    if let Some(effective) = resolved.effective(&TIMEOUT_HUMAN_PAUSE) {
        if effective.value.is_null() {
            return None;
        }
        if let Some(duration) = resolved.get::<Option<Duration>>(&TIMEOUT_HUMAN_PAUSE) {
            return Deadline::argument(
                &TIMEOUT_HUMAN_PAUSE,
                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            )
            .ok();
        }
        return None;
    }
    Some(Deadline::declared(&TIMEOUT_HUMAN_PAUSE))
}

fn declined_error(person: Option<String>, note: Option<String>) -> CallError {
    let message = match (&person, &note) {
        (Some(who), Some(why)) => format!("Human pause approval declined by `{who}`: {why}"),
        (Some(who), None) => format!("Human pause approval declined by `{who}`."),
        (None, Some(why)) => format!("Human pause approval declined: {why}"),
        (None, None) => "Human pause approval declined by a person.".to_owned(),
    };
    CallError::new(
        &HUMAN_PAUSE_DECLINED,
        message,
        &HumanPauseDeclinedDetails { person, note },
    )
}

async fn record_approval_audit(
    engine: &EngineContext,
    run_id: Option<RunId>,
    action: &ApprovalAction,
    person: &str,
    approved: bool,
    note: Option<&str>,
) {
    let origin = Origin {
        actor: Actor::Person {
            name: person.to_owned(),
        },
        surface: None,
        layer: None,
        run_id,
    };
    let now = engine.clock().timestamp();
    let mut details = json!({
        "action": action.kind_name(),
        "ended": if approved { "approved" } else { "declined" },
        "person": person,
        "summary": action.summary(),
    });
    if let Some(note) = note {
        details["note"] = json!(note);
    }
    if let Err(error) = engine
        .audit()
        .record(&origin, &HUMAN_PAUSE_ENDED, details, now)
        .await
    {
        tracing::warn!(%error, "could not record approval Human pause in Audit log");
    }
}

/// Details for recording a live Session's widened `session.source` domains in
/// the Audit log (ADR 0056).
pub(crate) struct SourceDomainsWidenedAudit<'a> {
    pub(crate) run_id: Option<RunId>,
    pub(crate) person: &'a str,
    pub(crate) session_id: &'a SessionId,
    pub(crate) source_kind: &'static str,
    pub(crate) before: &'a [String],
    pub(crate) after: &'a [String],
    pub(crate) added: &'a [String],
}

/// Records `session_source_domains_widened` in the Audit log when a person
/// approves widening a live Session source's allowed domains (ADRs 0056, 0092).
pub(crate) async fn record_source_domains_widened(
    engine: &EngineContext,
    audit: SourceDomainsWidenedAudit<'_>,
) {
    let origin = Origin {
        actor: Actor::Person {
            name: audit.person.to_owned(),
        },
        surface: None,
        layer: None,
        run_id: audit.run_id,
    };
    let now = engine.clock().timestamp();
    let details = json!({
        "scope": "session",
        "session_id": audit.session_id.0,
        "source": audit.source_kind,
        "before": audit.before,
        "after": audit.after,
        "added": audit.added,
    });
    if let Err(error) = engine
        .audit()
        .record(&origin, &SESSION_SOURCE_DOMAINS_WIDENED, details, now)
        .await
    {
        tracing::warn!(%error, "could not record session_source_domains_widened in Audit log");
    }
}

/// Records `session_source_domains_widened` in the Audit log when a person
/// approves an import or save that widens an existing Saved identity's domains
/// (ADRs 0056, 0092; #745/#1079).
pub(crate) async fn record_saved_identity_domains_widened(
    engine: &EngineContext,
    run_id: Option<RunId>,
    person: &str,
    identity_name: &str,
    before: &[String],
    after: &[String],
    added: &[String],
) {
    let origin = Origin {
        actor: Actor::Person {
            name: person.to_owned(),
        },
        surface: None,
        layer: None,
        run_id,
    };
    let now = engine.clock().timestamp();
    let details = json!({
        "scope": "saved_identity",
        "identity_name": identity_name,
        "before": before,
        "after": after,
        "added": added,
    });
    if let Err(error) = engine
        .audit()
        .record(&origin, &SESSION_SOURCE_DOMAINS_WIDENED, details, now)
        .await
    {
        tracing::warn!(%error, "could not record saved_identity domain widening in Audit log");
    }
}

/// Records one Audit log entry for a login import or borrow with the caller's
/// actor (ADRs 0056 and 0140).
pub(crate) async fn record_login_audit(
    context: &CallContext,
    run_id: Option<RunId>,
    layer: Option<SettingsLayer>,
    kind: &'static SharedTypeValue,
    details: Value,
) {
    let surface = context.surface();
    let origin = Origin {
        actor: Actor::ClientSurface { surface },
        surface: Some(surface),
        layer,
        run_id,
    };
    let now = Timestamp::try_from(context.engine().clock().point_in_time())
        .unwrap_or(Timestamp::UNIX_EPOCH);
    if let Err(error) = context
        .engine()
        .audit()
        .record(&origin, kind, details, now)
        .await
    {
        tracing::warn!(%error, kind = kind.name, "could not record login event in Audit log");
    }
}

/// Human-readable actor label for approval prompts.
pub(crate) fn caller_actor_label(context: &CallContext, is_recipe_run: bool) -> String {
    if is_recipe_run {
        format!("recipe ({})", context.surface().as_str())
    } else {
        context.surface().as_str().to_owned()
    }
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
    let domains: Vec<String> = match source {
        SessionSource::CookieHeader { domain, .. } => vec![domain.clone()],
        other => other.domains().to_vec(),
    };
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

#[cfg(test)]
mod tests {
    use goodfetch_protocol::page::pause::{
        HUMAN_PAUSE_ANSWER, HUMAN_PAUSE_KIND, HumanPauseAnswerChoice,
    };
    use goodfetch_protocol::page::{PageId, SessionId};
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};
    use tokio::sync::oneshot;

    use super::{
        ApprovalAction, ApprovalAnswerKind, Approvals, PendingApproval, SourceDomains,
        widened_identity_domains,
    };

    /// `*` in `session.source.domains` allows any domain only when written
    /// explicitly (ADR 0056).
    /// Covers: story:12-91, setting:session.source
    #[test]
    fn source_domains_star_allows_all_only_when_explicitly_written() {
        let narrow = SourceDomains::for_navigation(
            &SessionSource::RunningBrowser {
                browser: BrowserName::Chrome,
                domains: vec!["example.com".to_owned()],
                path: None,
            },
            false,
        )
        .expect("bound source");
        assert!(narrow.check_url("https://app.example.com/home").is_ok());
        assert_eq!(
            narrow.check_url("https://other.test/page"),
            Err("other.test".to_owned())
        );

        let star = SourceDomains::for_navigation(
            &SessionSource::RunningBrowser {
                browser: BrowserName::Chrome,
                domains: vec!["*".to_owned()],
                path: None,
            },
            false,
        )
        .expect("star source");
        assert!(star.check_url("https://other.test/page").is_ok());
        assert!(star.check_domain(".other.test").is_ok());
    }

    /// Overwriting an existing Saved identity with extra domains detects the
    /// exact widened registrable domains (ADR 0056; #745/#1079).
    #[test]
    fn widened_identity_domains_detects_added_domains_only() {
        assert_eq!(
            widened_identity_domains(&["example.com".to_owned()], &["example.com".to_owned()]),
            Vec::<String>::new()
        );
        assert_eq!(
            widened_identity_domains(
                &["example.com".to_owned()],
                &["sub.example.com".to_owned(), "other.test".to_owned()],
            ),
            vec!["other.test".to_owned()]
        );
        assert_eq!(
            widened_identity_domains(&["*".to_owned()], &["other.test".to_owned()]),
            Vec::<String>::new()
        );
        assert_eq!(
            widened_identity_domains(&[], &["example.com".to_owned()]),
            Vec::<String>::new()
        );
    }

    /// Every approval pause publishes `domains` and its expected answer kind,
    /// and `answer_human_pause` enforces the matching answer kind without
    /// dropping the waiting pause on a mismatched choice (ADR 0056; #1079).
    #[expect(
        clippy::too_many_lines,
        reason = "table-driven test checking all five approval action variants"
    )]
    #[test]
    fn approval_human_pause_validates_answer_kind_and_preserves_waiting_pause() {
        let approvals = Approvals::default();
        let now = std::time::SystemTime::UNIX_EPOCH;

        for (id, action, valid_choice, wrong_choice) in [
            (
                "approval-import",
                ApprovalAction::ImportLogin {
                    source_kind: "cookie_header",
                    domains: vec!["site.test".to_owned()],
                    target: "Saved identity `acct`".to_owned(),
                    added_domains: vec!["other.test".to_owned()],
                },
                HumanPauseAnswerChoice::Approve,
                HumanPauseAnswerChoice::AddDomain,
            ),
            (
                "approval-add",
                ApprovalAction::NavigateUnlistedDomain {
                    session_id: SessionId("r.session-1".to_owned()),
                    page_id: PageId("r.page-1".to_owned()),
                    source_kind: "running_browser",
                    domain: "other.test".to_owned(),
                    url: "https://other.test/login".to_owned(),
                    allowed: vec!["site.test".to_owned()],
                },
                HumanPauseAnswerChoice::AddDomain,
                HumanPauseAnswerChoice::Approve,
            ),
            (
                "approval-reimport",
                ApprovalAction::ReimportLogin {
                    session_id: SessionId("r.session-1".to_owned()),
                    page_id: Some(PageId("r.page-1".to_owned())),
                    source_kind: "state_file",
                    domains: vec!["site.test".to_owned()],
                    target: "Session `r.session-1`".to_owned(),
                },
                HumanPauseAnswerChoice::ApproveReimport,
                HumanPauseAnswerChoice::Done,
            ),
            (
                "approval-delete",
                ApprovalAction::DeleteIdentity {
                    name: "acct".to_owned(),
                    domains: vec!["site.test".to_owned()],
                },
                HumanPauseAnswerChoice::Approve,
                HumanPauseAnswerChoice::ApproveReimport,
            ),
            (
                "approval-export",
                ApprovalAction::ExportIdentity {
                    name: "acct".to_owned(),
                    domains: vec!["site.test".to_owned()],
                },
                HumanPauseAnswerChoice::Approve,
                HumanPauseAnswerChoice::ThisRun,
            ),
        ] {
            let details = action.details("mcp", now, None);
            assert!(
                details.get("domains").is_some(),
                "approval {id} must include domains: {details:?}"
            );
            assert!(
                details.get("reason").is_some(),
                "approval {id} must include reason: {details:?}"
            );
            let (tx, mut rx) = oneshot::channel();
            let item = goodfetch_protocol::needs_you::NeedsYouItem {
                id: id.to_owned(),
                kind: HUMAN_PAUSE_KIND.to_owned(),
                since: now,
                run: None,
                schedule: None,
                summary: action.summary(),
                actions: vec![HUMAN_PAUSE_ANSWER.name.to_owned()],
                details,
            };
            approvals.0.pending.lock().insert(
                id.to_owned(),
                PendingApproval {
                    item,
                    page_id: action.page_id(),
                    expected: action.expected_answer(),
                    tx: Some(tx),
                },
            );
            let mismatched = approvals
                .answer_human_pause(id, wrong_choice, "alice".to_owned(), None)
                .expect("pending approval exists");
            assert!(
                mismatched.is_err(),
                "mismatched choice {wrong_choice:?} must fail for {id}"
            );
            assert!(
                rx.try_recv().is_err(),
                "mismatched choice must not resolve {id}"
            );

            let ok = approvals
                .answer_human_pause(id, valid_choice, "alice".to_owned(), None)
                .expect("approval still waiting after mismatch")
                .expect("matching choice succeeds");
            assert!(ok.accepted);
            let decision = rx.try_recv().expect("decision delivered");
            assert!(decision.approved);
            assert_eq!(decision.person, "alice");
            assert_eq!(
                action.expected_answer() == ApprovalAnswerKind::AddDomain,
                matches!(action, ApprovalAction::NavigateUnlistedDomain { .. })
            );
        }
    }
}
