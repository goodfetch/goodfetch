//! One call of a Hook in code on an attempt (ADR 0104), at any stage: one
//! `crawl_hook.handle` request under the attempt's lease, waiting under
//! `timeout.hook`, its Label's before the Run's, the lease renewed before
//! it for that wait plus the lease's margin. Past it the call is cancelled
//! and the attempt fails with `deadline_exceeded`, which names the setting
//! and the stage. A Hook that raises fails the attempt with `hook_failed`,
//! which names the stage, the Hook and the Label: the program's own
//! exception as the program answered it, any other code wrapped. A call the
//! program gives back, answering `call_cancelled` with nothing closed,
//! releases the request, as its handler's would.
//!
//! [`ended_in_stage`] runs a request or page stage's chain, the Record
//! stage's `record_stage`.

mod classify;
mod single;

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::plugin_kinds::hook::{HookDriver, hook_failed};
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{ChainHop, FetchTiers, HandOver, PageFacts};
use goodfetch_protocol::foxhound::crawl::{CrawlRequest, PushedRecord};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookHandled, CrawlHookStage,
};
use goodfetch_protocol::foxhound::outcomes::{AttemptError, SkipReason};
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{PageId, PageResponse, SessionId};
use goodfetch_protocol::plugin::HookStageName;
use goodfetch_protocol::plugin::hook::{HOOKS, HookCallParams, HookEntry};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer,
};
use serde::Serialize;

use classify::{
    HookRpcError, apply_before_request_headers, blocked_in_hook, classify_rpc_error,
    deadline_exceeded_failure, parse_rewritten_url, raised, retry_in_hook,
    unexpected_ending_in_hook, validate_before_request_headers,
};
pub(super) use classify::{StageEnding, classify_stage_ending};
pub(crate) use single::SingleAskDrain;
pub(super) use single::{
    DirectAskDrain, SingleHookClassifyCtx, SingleHookDispatch, classify_single_hook_answer,
    dispatch_single_hook, single_hook_deadline,
};

use super::{Answer, failed, given_back};
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::lease::WorkItemLease;
use crate::policy::lease_for;
use crate::work_items::Leased;

/// What one Hook call needs from its attempt, borrowed without pulling the
/// rest of the attempt into this module.
#[derive(Clone, Copy)]
pub(super) struct HookTarget<'a> {
    pub(super) run: &'a CrawlRun,
    pub(super) context: &'a CallContext,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) hooks: &'a Hooks,
    pub(super) hand_over: &'a HandOver,
}

/// Rewritten URL, plain headers and Secret placeholder headers accumulated
/// across an attempt's `before_request` Hooks (ADRs 0092 and 0104):
/// placeholders stay unresolved until after the last Hook, and no later Hook
/// can read, overwrite or remove an earlier Hook's secret header.
#[derive(Clone, Debug, Default)]
pub(super) struct BeforeRequestChanges {
    pub(super) url: Option<goodfetch_frontier::ParsedUrl>,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) secret_headers: BTreeMap<String, SecretHeader>,
}

/// Borrowed page and owning Session sent in `crawl_hook.handle`'s `page`
/// field (matching [`goodfetch_protocol::foxhound::hook::HookPageRef`]).
#[derive(Clone, Copy, Serialize)]
pub(super) struct CallingPage<'a> {
    pub(super) page_id: &'a PageId,
    pub(super) session_id: &'a SessionId,
}

impl<'a> CallingPage<'a> {
    pub(super) const fn new(page_id: &'a PageId, session_id: &'a SessionId) -> Self {
        Self {
            page_id,
            session_id,
        }
    }
}

/// Stage-specific context passed to `crawl_hook.handle` (ADR 0104).
#[derive(Clone, Copy, Default)]
pub(super) struct StageContext<'a> {
    pub(super) tier: Option<&'a FetchTier>,
    pub(super) previous_error: Option<&'a AttemptError>,
    pub(super) response: Option<&'a PageResponse>,
    pub(super) page: Option<CallingPage<'a>>,
    /// Whether `goodfetch-page` already dispatched settings-named Hooks for
    /// this stage (browser navigations run `before_navigation`,
    /// `after_navigation`, and `page_ready` settings Hooks inside
    /// `Pages::navigate`).
    pub(super) settings_hooks_already_ran: bool,
}

impl<'a> StageContext<'a> {
    pub(super) fn before_tier(tier: &'a FetchTier) -> Self {
        Self {
            tier: Some(tier),
            ..Self::default()
        }
    }

    pub(super) fn after_fetch(
        tier: &'a FetchTier,
        response: Option<&'a PageResponse>,
        page: CallingPage<'a>,
        settings_hooks_already_ran: bool,
    ) -> Self {
        Self {
            tier: Some(tier),
            response,
            page: Some(page),
            settings_hooks_already_ran,
            ..Self::default()
        }
    }
}

/// What one call of a Hook sends, borrowed from the attempt: written as
/// `crawl_hook.handle`'s params are.
#[derive(Serialize)]
struct Calling<'a> {
    run_id: &'a RunId,
    hook: &'a str,
    stage: &'a CrawlHookStage,
    crawl_request: &'a CrawlRequest,
    attempt: u32,
    lease_epoch: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    record: Option<&'a PushedRecord>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    secret_headers: &'a BTreeMap<String, SecretHeader>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tier: Option<&'a FetchTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_error: Option<&'a AttemptError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<&'a PageResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<CallingPage<'a>>,
}

/// Maps a [`CrawlHookStage`] to its catalog [`HookStageName`].
const fn stage_name(stage: &CrawlHookStage) -> Option<HookStageName> {
    match stage {
        CrawlHookStage::BeforeRequest => Some(HookStageName::from_static("before_request")),
        CrawlHookStage::AfterResponse => Some(HookStageName::from_static("after_response")),
        CrawlHookStage::BeforeNavigation => Some(HookStageName::BEFORE_NAVIGATION),
        CrawlHookStage::AfterNavigation => Some(HookStageName::AFTER_NAVIGATION),
        CrawlHookStage::PageReady => Some(HookStageName::PAGE_READY),
        CrawlHookStage::BeforeRecordCommit => {
            Some(HookStageName::from_static("before_record_commit"))
        }
        _ => None,
    }
}

/// Runs settings-named process-Plugin Hooks (`hooks` setting) for `stage` in
/// layer order before the crawl's Hooks in code (ADR 0104).
pub(super) async fn run_settings_hooks<'a>(
    target: HookTarget<'_>,
    stage: &CrawlHookStage,
    entries: impl Iterator<Item = &'a HookEntry>,
    url: &str,
    page_id: Option<&PageId>,
) -> Result<(), Answer> {
    let entries: Vec<&HookEntry> = entries.collect();
    if entries.is_empty() {
        return Ok(());
    }
    let Some(stage_id) = stage_name(stage) else {
        return Ok(());
    };
    let label = target.leased.crawl_request.label.as_str();
    let settings = target.run.identity().settings().map(RunSettings::resolved);
    let clock = target.run.identity().clock();
    let deadline = target.hooks.deadline(label);
    let accounts = RunAccounts {
        identity: target.run.identity(),
        charging: target.run.charging(),
        trace: target.run.trace(),
    };
    for entry in entries {
        target
            .run
            .identity()
            .metrics()
            .counted_work()
            .count(Row::HookCalls);
        let Some(plugin_name) = entry.plugin.as_deref() else {
            let error = CallError::new(
                &CAPABILITY_UNAVAILABLE,
                format!(
                    "Hook `{}` at stage `{}` uses a Script Hook, which this engine does not build yet (`script_hooks`)",
                    entry.name,
                    stage.as_str()
                ),
                &CapabilityUnavailableDetails {
                    key: HOOKS.name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "script_hooks".to_owned(),
                    fix: "name a process Plugin with `plugin` instead of `script`".to_owned(),
                },
            );
            return Err(failed(&error));
        };
        let hook = target
            .run
            .plugins()
            .hook_for_run(
                plugin_name,
                &entry.name,
                &stage_id,
                settings,
                target.run.keys().secrets(),
            )
            .await
            .map_err(|error| match error {
                StartError::Refused(error) => failed(&error),
                StartError::Secret(error) => failed(&secret_error(&error)),
            })?;
        let params = HookCallParams {
            stage: stage_id,
            page: page_id.cloned(),
            url: Some(url.to_owned()),
            run: target.run.identity().id().clone(),
        };
        let outcome = HookDriver::new(&entry.name, &hook, &accounts, &clock, deadline)
            .call(&params, None)
            .await;
        if let Err(error) = outcome {
            let mapped = if error.code() == "deadline_exceeded"
                || error.code() == "limit_reached"
                || error.code() == "hook_failed"
            {
                error
            } else {
                hook_failed(
                    &stage_id,
                    &entry.name,
                    "PluginHookError",
                    error.message(),
                    Some(error.code().to_owned()),
                )
            };
            return Err(failed(&mapped));
        }
    }
    Ok(())
}

/// Runs the attempt's `before_request` Hook chain in declaration order,
/// after any settings-named `before_request` Hooks, accumulating plain
/// `headers` and Secret-placeholder `secret_headers` without resolving any
/// Secret value (ADRs 0092 and 0104). Returns `Ok(None)` without cloning when
/// no `before_request` Hook matches the request's Label.
pub(super) async fn before_request(
    target: HookTarget<'_>,
    stage_ctx: StageContext<'_>,
) -> Result<Option<BeforeRequestChanges>, Answer> {
    let label = target.leased.crawl_request.label.as_str();
    run_settings_hooks(
        target,
        &CrawlHookStage::BeforeRequest,
        target
            .hooks
            .settings_on_request(&CrawlHookStage::BeforeRequest, label),
        &target.leased.crawl_request.url,
        None,
    )
    .await?;
    let hooks: Vec<&CrawlHookDeclaration> = target
        .hooks
        .on_request(&CrawlHookStage::BeforeRequest, label)
        .collect();
    if hooks.is_empty() {
        return Ok(None);
    }
    let mut request = target.leased.crawl_request.clone();
    let mut secret_headers: BTreeMap<String, SecretHeader> = target.leased.secret_headers.clone();
    let mut rewritten_url: Option<goodfetch_frontier::ParsedUrl> = None;
    for hook in hooks {
        let handled = call_hook(target, hook, &request, &secret_headers, None, stage_ctx).await?;
        if let Some(ending) = handled.ending {
            return Err(match classify_stage_ending(hook, label, ending) {
                Ok(StageEnding::Skip { message }) => Answer::HookSkipped(message),
                Ok(_) => unreachable!("before_request only permits Skip"),
                Err(failure) => Answer::failed(*failure),
            });
        }
        if let Some(new_url) = handled.url.as_deref() {
            let checked = check_rewritten_url(target, hook, label, &request, new_url).await?;
            checked.as_str().clone_into(&mut request.url);
            rewritten_url = Some(checked);
        }
        apply_before_request_headers(
            hook,
            label,
            handled,
            &mut request.headers,
            &mut secret_headers,
        )?;
    }
    Ok(Some(BeforeRequestChanges {
        url: rewritten_url,
        headers: request.headers,
        secret_headers,
    }))
}

/// Parses a `before_request` Hook's rewritten URL and checks it against the
/// crawl's scope and the Run's domain policy (ADRs 0093 and 0104).
async fn check_rewritten_url(
    target: HookTarget<'_>,
    hook: &CrawlHookDeclaration,
    label: &str,
    request: &CrawlRequest,
    raw: &str,
) -> Result<goodfetch_frontier::ParsedUrl, Answer> {
    let parsed =
        parse_rewritten_url(hook, label, raw).map_err(|failure| Answer::failed(*failure))?;
    let hop = ChainHop {
        crawl_request: request.id.clone(),
        url: parsed.clone(),
        method: request.method.clone(),
        body: None,
    };
    let judged = target.hand_over.of_run.hops.rewrite(hop).await;
    classify_rewrite_hop(judged, parsed, target.run.identity().id(), &hook.name)
}

/// Maps a Frontier `hops.rewrite` result for a `before_request` URL rewrite,
/// failing closed whenever the Run state cannot verify scope or domain policy.
fn classify_rewrite_hop(
    judged: Result<goodfetch_frontier::Hop, goodfetch_engine::run_state::RunStateError>,
    parsed: goodfetch_frontier::Url,
    run_id: &RunId,
    hook_name: &str,
) -> Result<goodfetch_frontier::ParsedUrl, Answer> {
    match judged {
        Ok(goodfetch_frontier::Hop::OutOfScope) => Err(Answer::Refused(SkipReason::OutOfScope)),
        Ok(goodfetch_frontier::Hop::DomainPolicy) => Err(Answer::Refused(SkipReason::DomainPolicy)),
        Ok(goodfetch_frontier::Hop::Follow | goodfetch_frontier::Hop::Duplicate) => {
            Ok(goodfetch_frontier::ParsedUrl::from_url(parsed))
        }
        Err(error) => {
            tracing::warn!(
                %error,
                %run_id,
                hook = hook_name,
                url = %parsed,
                "before_request URL rewrite check failed; failing closed"
            );
            if matches!(
                error,
                goodfetch_engine::run_state::RunStateError::Closed
                    | goodfetch_engine::run_state::RunStateError::Fenced { .. }
            ) {
                Err(Answer::LeaseEnded)
            } else {
                Err(Answer::Refused(SkipReason::DomainPolicy))
            }
        }
    }
}

/// Runs the attempt's `after_response` Hooks in declaration order, applying
/// any `{ body }` replacement to `tiers`' page so later Hooks and the handler
/// see it, and ending the attempt on `block(cause, message?)` or
/// `retry(message)` (ADR 0104). Returns updated [`PageFacts`] when a served
/// page's body was replaced.
pub(super) async fn after_response(
    target: HookTarget<'_>,
    before: Option<BeforeRequestChanges>,
    stage_ctx: StageContext<'_>,
    tiers: &FetchTiers,
) -> Result<Option<PageFacts>, Answer> {
    let label = target.leased.crawl_request.label.as_str();
    let effective_url = before
        .as_ref()
        .and_then(|changes| {
            changes
                .url
                .as_ref()
                .map(goodfetch_frontier::ParsedUrl::as_str)
        })
        .unwrap_or(&target.leased.crawl_request.url);
    run_settings_hooks(
        target,
        &CrawlHookStage::AfterResponse,
        target
            .hooks
            .settings_on_request(&CrawlHookStage::AfterResponse, label),
        effective_url,
        stage_ctx.page.map(|page| page.page_id),
    )
    .await?;
    let hooks: Vec<&CrawlHookDeclaration> = target
        .hooks
        .on_request(&CrawlHookStage::AfterResponse, label)
        .collect();
    if hooks.is_empty() {
        return Ok(None);
    }
    let (request, secret_headers) = effective_hook_request(target, before);
    let mut updated_facts: Option<PageFacts> = None;
    let mut current_response = stage_ctx.response.cloned();
    for hook in hooks {
        let iter_ctx = StageContext {
            response: current_response.as_ref(),
            ..stage_ctx
        };
        let handled = call_hook(target, hook, &request, &secret_headers, None, iter_ctx).await?;
        if let Some(ending) = handled.ending {
            return Err(match classify_stage_ending(hook, label, ending) {
                Ok(StageEnding::Block { cause, message }) => Answer::failed(blocked_in_hook(
                    &cause,
                    message,
                    current_response.as_ref(),
                    &request.url,
                )),
                Ok(StageEnding::Retry { message }) => Answer::failed(retry_in_hook(&message)),
                Ok(_) => unreachable!("after_response only permits Block or Retry"),
                Err(failure) => Answer::failed(*failure),
            });
        }
        if let Some(body) = handled.body
            && let Some(page) = stage_ctx.page
        {
            let bytes = body.bytes().to_vec();
            let new_len = bytes.len();
            let request_id = current_response.as_ref().map(|r| r.request_id.as_str());
            let encoding = goodfetch_engine::run_files::BodyEncodingHint::new(
                current_response
                    .as_ref()
                    .and_then(|r| r.encoding.as_deref()),
                current_response
                    .as_ref()
                    .and_then(|r| r.headers.get("content-type").map(String::as_str)),
            );
            if let Some(facts) = tiers
                .replace_body(
                    target.run.browser(),
                    page.page_id,
                    request_id,
                    bytes,
                    encoding,
                )
                .await
            {
                if let Some(response) = facts.response.clone() {
                    current_response = Some(response);
                }
                updated_facts = Some(facts);
            } else if let Some(response) = &mut current_response {
                response
                    .headers
                    .insert("content-length".to_owned(), new_len.to_string());
            }
        }
    }
    Ok(updated_facts)
}

fn effective_hook_request(
    target: HookTarget<'_>,
    before: Option<BeforeRequestChanges>,
) -> (CrawlRequest, BTreeMap<String, SecretHeader>) {
    match before {
        Some(changes) => {
            let mut request = target.leased.crawl_request.clone();
            if let Some(url) = changes.url {
                url.as_str().clone_into(&mut request.url);
            }
            request.headers = changes.headers;
            (request, changes.secret_headers)
        }
        None => (
            target.leased.crawl_request.clone(),
            target.leased.secret_headers.clone(),
        ),
    }
}

/// The attempt through the Hooks of the request or page stage `stage` its
/// request's Label reaches, in the order declared, each after the one
/// before returned: `None` once every one returned, none when no Hook is
/// there, else how the first that did not ended the attempt.
pub(super) async fn ended_in_stage(
    target: HookTarget<'_>,
    before: Option<BeforeRequestChanges>,
    stage: &CrawlHookStage,
    stage_ctx: StageContext<'_>,
) -> Option<Answer> {
    let label = target.leased.crawl_request.label.as_str();
    let effective_url = before
        .as_ref()
        .and_then(|changes| {
            changes
                .url
                .as_ref()
                .map(goodfetch_frontier::ParsedUrl::as_str)
        })
        .unwrap_or(&target.leased.crawl_request.url);
    if !stage_ctx.settings_hooks_already_ran
        && let Err(answer) = run_settings_hooks(
            target,
            stage,
            target.hooks.settings_on_request(stage, label),
            effective_url,
            stage_ctx.page.map(|page| page.page_id),
        )
        .await
    {
        return Some(answer);
    }
    let hooks: Vec<&CrawlHookDeclaration> = target.hooks.on_request(stage, label).collect();
    if hooks.is_empty() {
        return None;
    }
    let (request, secret_headers) = effective_hook_request(target, before);
    for hook in hooks {
        match call_hook(target, hook, &request, &secret_headers, None, stage_ctx).await {
            Ok(handled) => {
                if let Some(ending) = handled.ending {
                    return Some(unexpected_ending_in_hook(hook, label, &ending));
                }
            }
            Err(answer) => return Some(answer),
        }
    }
    None
}

/// One call of `hook`, on `record` at the Record stage: returns the Hook's
/// [`CrawlHookHandled`] answer, or how the attempt ended on failure.
pub(super) async fn call_record_hook(
    target: HookTarget<'_>,
    hook: &CrawlHookDeclaration,
    record: &PushedRecord,
) -> Result<CrawlHookHandled, Answer> {
    let empty = BTreeMap::new();
    call_hook(
        target,
        hook,
        &target.leased.crawl_request,
        &empty,
        Some(record),
        StageContext::default(),
    )
    .await
}

/// Records one `crawl_hook.handle` wire message at the dispatch boundary:
/// `F5.calls` when a matching Hook is called, or `F5.messages_no_hook` when a
/// message is dispatched for a stage with no matching Hook (ADR 0140).
pub fn count_hook_wire_message(work: &CountedWork, has_matching_hook: bool) {
    if has_matching_hook {
        work.count(Row::HookCalls);
    } else {
        work.count(Row::HookMessagesNoHook);
    }
}

/// Sends one `crawl_hook.handle` call for `hook` with `crawl_request`,
/// `secret_headers` (placeholders only) and optional `record`.
async fn call_hook(
    target: HookTarget<'_>,
    hook: &CrawlHookDeclaration,
    crawl_request: &CrawlRequest,
    secret_headers: &BTreeMap<String, SecretHeader>,
    record: Option<&PushedRecord>,
    stage_ctx: StageContext<'_>,
) -> Result<CrawlHookHandled, Answer> {
    let work = target.run.identity().metrics().counted_work();
    count_hook_wire_message(work, true);
    let label = target.leased.crawl_request.label.as_str();
    let stage = &hook.stage;
    let calling = Calling {
        run_id: target.run.identity().id(),
        hook: &hook.name,
        stage,
        crawl_request,
        attempt: target.leased.attempt,
        lease_epoch: target.leased.lease_epoch,
        record,
        secret_headers,
        tier: stage_ctx.tier,
        previous_error: stage_ctx.previous_error,
        response: stage_ctx.response,
        page: stage_ctx.page,
    };
    let deadline = target.hooks.deadline(label);
    target
        .lease
        .renew(target.lease.length().max(lease_for(deadline.duration())));
    let Ok(mut sent) = target
        .context
        .client()
        .send::<CrawlHookHandled>(&CRAWL_HOOK_HANDLE, &calling)
        .await
    else {
        return Err(Answer::ClientGone);
    };
    let clock = target.run.identity().clock();
    tokio::select! {
        biased;
        answer = deadline.within(&clock, stage.waited_for(), sent.answer()) => match answer {
            Ok(Ok(handled)) => Ok(handled),
            Ok(Err(ClientRequestError::Failed { code, details, .. })) if given_back(&code, &details) => {
                Err(Answer::Released)
            }
            Ok(Err(error)) => match classify_rpc_error(stage, (&hook.name, label), error) {
                HookRpcError::Failed(failure) => Err(Answer::failed(failure)),
                HookRpcError::Transport(_) => Err(Answer::ClientGone),
            },
            Err(exceeded) => {
                sent.cancel().await;
                Err(Answer::failed(deadline_exceeded_failure(&exceeded)))
            }
        },
        _ = target.lease.ended() => {
            sent.cancel().await;
            Err(Answer::LeaseEnded)
        }
    }
}

#[cfg(test)]
mod tests;
