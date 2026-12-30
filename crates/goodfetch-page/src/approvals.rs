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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::sync::{AtomicU64, Ordering};

use goodfetch_engine::audit::Origin;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::needs_you::{Answering, Changes, NeedsYouSource, Primitives, SourceContext};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError, EngineContext, host_name};
use goodfetch_protocol::audit::{Actor, HUMAN_PAUSE_ENDED};
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CallCancelledDetails, CancelledBy, ClosedValue, WaitedFor,
};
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
use goodfetch_protocol::run::{HumanPause, RunId};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_HUMAN_PAUSE};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::browser_run::BrowserRun;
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
    /// to normal egress rules. Unnormalizable HTTP(S) hosts fail closed unless
    /// these bounds explicitly hold `"*"`.
    ///
    /// # Errors
    ///
    /// Returns the unlisted registrable domain (or raw unnormalizable host)
    /// when `url` is outside `allowed`.
    pub(crate) fn check_url(&self, url: &str) -> Result<(), String> {
        let Ok(parsed) = url::Url::parse(url) else {
            return Ok(());
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return Ok(());
        }
        let domain = match parsed.host() {
            Some(url::Host::Domain(host)) => {
                let Some(normalized) = normalize_host(host) else {
                    return if self.allowed.lock().contains("*") {
                        Ok(())
                    } else {
                        Err(host.to_owned())
                    };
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

    /// Whether `domain` is a valid normalizable host or IP that can be added
    /// to these bounds via [`Self::allow_domain`] (never `*` or non-LDH hosts).
    pub(crate) fn is_normalizable_domain(domain: &str) -> bool {
        normalize_host(domain).is_some()
    }

    /// Checks whether a cookie or storage domain (with or without a single
    /// leading `.`) falls within the allowed registrable domains (ADR 0092;
    /// #746).
    ///
    /// # Errors
    ///
    /// Returns the unlisted registrable domain when `domain` is outside `allowed`.
    pub(crate) fn check_domain(&self, domain: &str) -> Result<(), String> {
        let trimmed = domain.trim();
        let candidate = trimmed.strip_prefix('.').unwrap_or(trimmed);
        let Some(normalized) = normalize_host(candidate) else {
            return Err(candidate.to_owned());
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

    /// Snapshots these domain bounds for run-state persistence across recovery
    /// (#4784).
    pub(crate) fn snapshot(&self) -> (&'static str, bool, Vec<String>) {
        let allowed = self.allowed.lock().iter().cloned().collect();
        (self.source_kind, self.requires_human_approval, allowed)
    }

    /// Reconstructs navigation domain bounds persisted in run state (#4784).
    pub(crate) fn from_snapshot(
        source_kind: &'static str,
        requires_human_approval: bool,
        allowed: Vec<String>,
    ) -> Self {
        let mut normalized = BTreeSet::new();
        for domain in allowed {
            if domain == "*" {
                normalized.insert("*".to_owned());
            } else if let Some(entry) = normalize_domain(&domain) {
                normalized.insert(entry);
            }
        }
        Self {
            source_kind,
            requires_human_approval,
            allowed: Mutex::new(normalized),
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

/// Normalizes a strict host name (no leading `.`) to its lowercase registrable
/// domain (ADR 0117).
fn normalize_host(host: &str) -> Option<String> {
    let key = host_name::valid_key(host)?;
    Some(host_name::registrable(&key).unwrap_or(&key).to_owned())
}

/// Normalizes a domain string (allowing at most one leading `.`) to its
/// lowercase registrable domain (ADR 0117).
fn normalize_domain(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    let candidate = trimmed.strip_prefix('.').unwrap_or(trimmed);
    normalize_host(candidate)
}

/// Which positive `human_pause.answer` choice resolves a pending approval pause
mod action;
pub(crate) use action::{
    ApprovalAction, ApprovalAnswerKind, approval_action_for_source, source_approval_domains,
    source_requires_approval, widened_identity_domains,
};

/// Live Session scope for an approval pause tied to an existing Session
/// (`session.save_identity`, `reimport_source`): closing or ending the Session
/// unblocks the waiting approval with `call_cancelled` (`closed: "session"`)
/// and clears `needs_you.list`.
pub(crate) struct SessionScope {
    pub(crate) owner: CancellationToken,
    pub(crate) ended: watch::Receiver<bool>,
}

/// Parameters for waiting on a person's approval.
pub(crate) struct ApprovalWait<'a> {
    pub(crate) action: ApprovalAction,
    pub(crate) operation: &'static str,
    pub(crate) actor: String,
    pub(crate) run: Option<&'a BrowserRun>,
    pub(crate) session: Option<SessionScope>,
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

    fn register_pending(
        &self,
        action: &ApprovalAction,
        operation: &'static str,
        actor: &str,
        run_id: Option<RunId>,
        since: std::time::SystemTime,
        deadline_at: Option<std::time::SystemTime>,
    ) -> (ApprovalGuard, oneshot::Receiver<ApprovalDecision>, String) {
        let seq = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("approval-{seq}");
        let summary = action.summary();
        let item = NeedsYouItem {
            id: id.clone(),
            kind: HUMAN_PAUSE_KIND.to_owned(),
            since,
            run: run_id,
            schedule: None,
            summary: summary.clone(),
            actions: vec![HUMAN_PAUSE_ANSWER.name.to_owned()],
            details: action.details(operation, actor, since, deadline_at),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.0.pending.lock();
            pending.insert(
                id.clone(),
                PendingApproval {
                    item,
                    page_id: action.page_id(),
                    expected: action.expected_answer(),
                    tx: Some(tx),
                },
            );
        }
        self.notify_changed();
        let guard = ApprovalGuard {
            shared: Arc::clone(&self.0),
            id,
        };
        (guard, rx, summary)
    }

    /// Waits for a person to approve or decline `params.action` under
    /// `timeout.human_pause`, never skipped by `session.recovery.human_pause: false`.
    pub(crate) async fn wait_for_approval(
        &self,
        params: ApprovalWait<'_>,
    ) -> Result<String, CallError> {
        let ApprovalWait {
            action,
            operation,
            actor,
            run,
            session,
            engine,
            cancellation,
        } = params;
        check_approval_pre_entry(run, session.as_ref(), &cancellation)?;
        let clock = engine.clock();
        let since = clock.point_in_time();
        let started = clock.now();
        let deadline = approval_deadline(run, engine).await;
        let deadline_at = deadline.as_ref().map(|limit| since + limit.duration());
        let run_id = run.map(|r| r.identity.id().clone());

        let (_guard, rx, summary) = self.register_pending(
            &action,
            operation,
            &actor,
            run_id.clone(),
            since,
            deadline_at,
        );
        let (session_name, page_name) = action.session_and_page();
        let raised_by = action.pause_origin();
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

        let decision = await_approval_decision(
            rx,
            run,
            session.as_ref(),
            &cancellation,
            &clock,
            started,
            deadline.as_ref(),
        )
        .await?;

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

fn is_run_stopping(run: &BrowserRun) -> bool {
    run.identity.stop_reason().is_some() || run.identity.owner().is_cancelled()
}

async fn run_stopping(run: Option<&BrowserRun>) {
    let Some(run) = run else {
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        _ = run.identity.stopping() => {}
        () = run.identity.owner().cancelled() => {}
    }
}

fn check_approval_pre_entry(
    run: Option<&BrowserRun>,
    session: Option<&SessionScope>,
    cancellation: &CancellationToken,
) -> Result<(), CallError> {
    if let Some(run) = run
        && is_run_stopping(run)
    {
        return Err(crate::errors::run_stopped(&run.identity));
    }
    if is_session_stopping(session) {
        return Err(crate::errors::cancelled(
            CancelledBy::Program,
            ClosedValue::Session,
        ));
    }
    if cancellation.is_cancelled() {
        return Err(approval_cancelled(run, session));
    }
    Ok(())
}

async fn await_approval_decision(
    rx: oneshot::Receiver<ApprovalDecision>,
    run: Option<&BrowserRun>,
    session: Option<&SessionScope>,
    cancellation: &CancellationToken,
    clock: &goodfetch_engine::clock::Clock,
    started: tokio::time::Instant,
    deadline: Option<&Deadline>,
) -> Result<ApprovalDecision, CallError> {
    let mut timer = std::pin::pin!(async {
        if let Some(limit) = deadline {
            clock.sleep(limit.duration()).await;
        } else {
            std::future::pending::<()>().await;
        }
    });

    tokio::select! {
        biased;
        () = run_stopping(run) => Err(crate::errors::run_stopped(
            &run.expect("invariant: run_stopping resolves only when run is Some")
                .identity,
        )),
        () = session_stopping(session) => Err(if let Some(run) = run
            && is_run_stopping(run)
        {
            crate::errors::run_stopped(&run.identity)
        } else {
            crate::errors::cancelled(CancelledBy::Program, ClosedValue::Session)
        }),
        () = cancellation.cancelled() => Err(approval_cancelled(run, session)),
        res = rx => res.map_err(|_| approval_cancelled(run, session)),
        () = &mut timer => {
            let elapsed = clock.now() - started;
            let limit = deadline
                .expect("invariant: timer fired only when deadline is Some");
            Err(limit.exceeded(WaitedFor::ANSWER, elapsed))
        }
    }
}

fn is_session_stopping(session: Option<&SessionScope>) -> bool {
    session.is_some_and(|scope| scope.owner.is_cancelled() || *scope.ended.borrow())
}

async fn session_stopping(session: Option<&SessionScope>) {
    let Some(scope) = session else {
        std::future::pending::<()>().await;
        return;
    };
    let mut ended = scope.ended.clone();
    tokio::select! {
        () = scope.owner.cancelled() => {}
        _ = ended.wait_for(|ended| *ended) => {}
    }
}

fn approval_cancelled(run: Option<&BrowserRun>, session: Option<&SessionScope>) -> CallError {
    if let Some(run) = run
        && is_run_stopping(run)
    {
        return crate::errors::run_stopped(&run.identity);
    }
    if is_session_stopping(session) {
        return crate::errors::cancelled(CancelledBy::Program, ClosedValue::Session);
    }
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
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
    } else if context.acts_for_model() && !context.connection_acts_for_model() {
        format!("model ({})", context.surface().as_str())
    } else {
        context.surface().as_str().to_owned()
    }
}

#[cfg(test)]
mod tests;
