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

use std::collections::BTreeMap;

use goodfetch_counted_work::Row;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::plugin_kinds::hook::{HookDriver, hook_failed};
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError, hostile_input};
use goodfetch_protocol::foxhound::crawl::{CrawlRequest, HANDLER_FAILED, PushedRecord};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookHandled, CrawlHookStage,
    is_allowed_crawl_secret_header,
};
use goodfetch_protocol::foxhound::outcomes::AttemptError;
use goodfetch_protocol::hook::{
    HEADER_FORBIDDEN, HOOK_FAILED, HeaderForbiddenDetails, HookFailedDetails,
    is_forbidden_request_header,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_protocol::plugin::HookStageName;
use goodfetch_protocol::plugin::hook::{HOOKS, HookCallParams, HookEntry};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer,
};
use serde::Serialize;
use serde_json::{Map, Value};

use super::{Answer, failed, given_back};
use crate::crawl_run::CrawlRun;
use crate::delivery::failure::AttemptFailure;
use crate::hooks::Hooks;
use crate::lease::WorkItemLease;
use crate::policy::lease_for;
use crate::work_items::{Leased, is_http_token_byte};

/// What one Hook call needs from its attempt, borrowed without pulling the
/// rest of the attempt into this module.
#[derive(Clone, Copy)]
pub(super) struct HookTarget<'a> {
    pub(super) run: &'a CrawlRun,
    pub(super) context: &'a CallContext,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) hooks: &'a Hooks,
}

/// Plain headers and Secret placeholder headers accumulated across an
/// attempt's `before_request` Hooks (ADRs 0092 and 0104): placeholders stay
/// unresolved until after the last Hook, and no later Hook can read or
/// overwrite an earlier Hook's secret header.
#[derive(Clone, Debug, Default)]
pub(super) struct BeforeRequestChanges {
    pub(super) headers: BTreeMap<String, String>,
    pub(super) secret_headers: BTreeMap<String, SecretHeader>,
}

/// Stage-specific context passed to `crawl_hook.handle` (ADR 0104).
#[derive(Clone, Copy, Default)]
pub(super) struct StageContext<'a> {
    pub(super) tier: Option<&'a FetchTier>,
    pub(super) previous_error: Option<&'a AttemptError>,
    pub(super) response: Option<&'a PageResponse>,
    pub(super) page_id: Option<&'a PageId>,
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
        page_id: &'a PageId,
        settings_hooks_already_ran: bool,
    ) -> Self {
        Self {
            tier: Some(tier),
            response,
            page_id: Some(page_id),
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
    page_id: Option<&'a PageId>,
}

/// Maps a [`CrawlHookStage`] to its catalog [`HookStageName`].
fn stage_name(stage: &CrawlHookStage) -> Option<HookStageName> {
    match stage {
        CrawlHookStage::Unknown(_) => None,
        known => serde_json::from_value(Value::String(known.as_str().to_owned())).ok(),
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
    let settings = target
        .run
        .browser
        .identity
        .settings()
        .map(RunSettings::resolved);
    let clock = target.run.browser.identity.clock();
    let deadline = target.hooks.deadline(label);
    let accounts = RunAccounts {
        identity: &target.run.browser.identity,
        charging: &target.run.browser.charging,
        trace: &target.run.browser.trace,
    };
    for entry in entries {
        target
            .run
            .browser
            .identity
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
            .browser
            .plugins
            .hook_for_run(
                plugin_name,
                &entry.name,
                &stage_id,
                settings,
                target.run.browser.keys.secrets(),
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
            run: target.run.browser.identity.id().clone(),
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
    for hook in hooks {
        let handled = call_hook(target, hook, &request, &secret_headers, None, stage_ctx).await?;
        apply_before_request_headers(
            hook,
            label,
            handled,
            &mut request.headers,
            &mut secret_headers,
        )?;
    }
    Ok(Some(BeforeRequestChanges {
        headers: request.headers,
        secret_headers,
    }))
}

fn apply_before_request_headers(
    hook: &CrawlHookDeclaration,
    label: &str,
    handled: CrawlHookHandled,
    plain_headers: &mut BTreeMap<String, String>,
    secret_headers: &mut BTreeMap<String, SecretHeader>,
) -> Result<(), Answer> {
    let claimed_before: Vec<String> = secret_headers.keys().cloned().collect();
    let mut plain_added_by_hook: Vec<String> = Vec::new();
    if let Some(returned) = handled.headers {
        for (name, value) in returned {
            check_hook_header_name(&name)?;
            if is_forbidden_request_header(&name) {
                return Err(forbidden_header_in_hook(hook, label, &name));
            }
            hostile_input::check_header_value(&name, &value)
                .map_err(|invalid| failed(&invalid.error()))?;
            if claimed_before
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            plain_added_by_hook.push(name.clone());
            plain_headers.retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
            plain_headers.insert(name, value);
        }
    }
    if let Some(returned) = handled.secret_headers {
        let mut added_by_hook: Vec<String> = Vec::new();
        for (name, secret_header) in returned {
            check_hook_header_name(&name)?;
            if !is_allowed_crawl_secret_header(&name, &secret_header) {
                return Err(forbidden_header_in_hook(hook, label, &name));
            }
            if added_by_hook
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                return Err(failed(&CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("the header `{name}` is named twice in `secret_headers`"),
                )));
            }
            if plain_added_by_hook
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                return Err(failed(&CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "the header `{name}` cannot appear in both `headers` and `secret_headers`"
                    ),
                )));
            }
            check_secret_header_parts(&name, &secret_header)?;
            if claimed_before
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            added_by_hook.push(name.clone());
            plain_headers.retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
            secret_headers.insert(name, secret_header);
        }
    }
    Ok(())
}

fn check_hook_header_name(name: &str) -> Result<(), Answer> {
    hostile_input::check_header_value(name, name).map_err(|invalid| failed(&invalid.error()))?;
    if name.is_empty() || !name.bytes().all(is_http_token_byte) {
        return Err(failed(&CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("The header name `{name}` is not a valid HTTP header token."),
        )));
    }
    Ok(())
}

fn check_secret_header_parts(name: &str, header: &SecretHeader) -> Result<(), Answer> {
    match header {
        SecretHeader::Value {
            prefix: Some(prefix),
            ..
        } => {
            hostile_input::check_header_value(name, prefix)
                .map_err(|invalid| failed(&invalid.error()))?;
        }
        SecretHeader::Basic { username, .. } => {
            hostile_input::check_header_value(name, username)
                .map_err(|invalid| failed(&invalid.error()))?;
        }
        SecretHeader::Value { prefix: None, .. } => {}
    }
    Ok(())
}

/// Wraps `header_forbidden` in `hook_failed` for a `before_request` Hook that
/// returned a forbidden header (ADRs 0033 and 0104).
fn forbidden_header_in_hook(hook: &CrawlHookDeclaration, label: &str, name: &str) -> Answer {
    let error = CallError::new(
        &HEADER_FORBIDDEN,
        format!(
            "The header `{name}` is forbidden on a crawl request: remove it and use the engine's session, proxy or method APIs instead."
        ),
        &HeaderForbiddenDetails {
            name: name.to_owned(),
        },
    );
    let empty = Map::new();
    Answer::failed(raised(
        &hook.stage,
        (&hook.name, label),
        (error.code().to_owned(), error.retryable()),
        error.message(),
        error.details().unwrap_or(&empty),
    ))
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
    if !stage_ctx.settings_hooks_already_ran
        && let Err(answer) = run_settings_hooks(
            target,
            stage,
            target.hooks.settings_on_request(stage, label),
            &target.leased.crawl_request.url,
            stage_ctx.page_id,
        )
        .await
    {
        return Some(answer);
    }
    let hooks: Vec<&CrawlHookDeclaration> = target.hooks.on_request(stage, label).collect();
    if hooks.is_empty() {
        return None;
    }
    let (request, secret_headers) = match before {
        Some(changes) => (
            CrawlRequest {
                headers: changes.headers,
                ..target.leased.crawl_request.clone()
            },
            changes.secret_headers,
        ),
        None => (
            target.leased.crawl_request.clone(),
            target.leased.secret_headers.clone(),
        ),
    };
    for hook in hooks {
        if let Err(answer) =
            call_hook(target, hook, &request, &secret_headers, None, stage_ctx).await
        {
            return Some(answer);
        }
    }
    None
}

/// One call of `hook`, on `record` at the Record stage: `None` once it
/// returned, else how the attempt ends.
pub(super) async fn called(
    target: HookTarget<'_>,
    hook: &CrawlHookDeclaration,
    record: Option<&PushedRecord>,
) -> Option<Answer> {
    let empty = BTreeMap::new();
    call_hook(
        target,
        hook,
        &target.leased.crawl_request,
        &empty,
        record,
        StageContext::default(),
    )
    .await
    .err()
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
    target
        .run
        .browser
        .identity
        .metrics()
        .counted_work()
        .count(Row::HookCalls);
    let label = target.leased.crawl_request.label.as_str();
    let stage = &hook.stage;
    let calling = Calling {
        run_id: target.run.browser.identity.id(),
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
        page_id: stage_ctx.page_id,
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
    let clock = target.run.browser.identity.clock();
    let raised = |code, message: &str, details: &Map<String, Value>| {
        Answer::failed(raised(stage, (&hook.name, label), code, message, details))
    };
    tokio::select! {
        biased;
        answer = deadline.within(&clock, stage.waited_for(), sent.answer()) => match answer {
            Ok(Ok(handled)) => Ok(handled),
            Ok(Err(ClientRequestError::Failed { code, details, .. })) if given_back(&code, &details) => {
                Err(Answer::Released)
            }
            Ok(Err(ClientRequestError::Failed { code, retryable, message, details })) => {
                Err(raised((code, retryable), &message, &details))
            }
            Ok(Err(ClientRequestError::Malformed(message))) => Err(raised(
                (HOOK_FAILED.name.to_owned(), true),
                &message,
                &Map::new(),
            )),
            Ok(Err(_)) => Err(Answer::ClientGone),
            Err(exceeded) => {
                sent.cancel().await;
                Err(Answer::failed(AttemptFailure::entered(
                    exceeded.code().to_owned(),
                    exceeded.retryable(),
                    exceeded.message().to_owned(),
                    exceeded.details().cloned().unwrap_or_default(),
                )))
            }
        },
        _ = target.lease.ended() => {
            sent.cancel().await;
            Err(Answer::LeaseEnded)
        }
    }
}

/// The `hook_failed` of the Hook `hook` at `stage` on a request of
/// `label`, whose call failed with `code`, retryable or not, `message` and
/// `details`. The program's own exception, a `hook_failed` or a
/// `handler_failed` as an SDK answers it, keeps what its details say of the
/// exception and the code it wraps, if any; any other code is the code the
/// Hook raised, wrapped, and retried as its own flag says.
fn raised(
    stage: &CrawlHookStage,
    (hook, label): (&str, &str),
    (code, retryable): (String, bool),
    message: &str,
    details: &Map<String, Value>,
) -> AttemptFailure {
    let text = |name: &str| details.get(name).and_then(Value::as_str).map(str::to_owned);
    let own = code == HOOK_FAILED.name || code == HANDLER_FAILED.name;
    let exception_message = text("exception_message").unwrap_or_else(|| message.to_owned());
    let failed = HookFailedDetails {
        stage: stage.into(),
        hook: hook.to_owned(),
        label: Some(label.to_owned()),
        exception_type: text("exception_type").unwrap_or_else(|| {
            if own {
                "Error".to_owned()
            } else {
                code.clone()
            }
        }),
        exception_message: exception_message.clone(),
        exception_stack: text("exception_stack").unwrap_or_default(),
        wrapped_code: if own {
            text("wrapped_code").filter(|_| code == HOOK_FAILED.name)
        } else {
            Some(code)
        },
    };
    let message = format!(
        "The `{}` Hook `{hook}` raised: {exception_message}",
        stage.as_str()
    );
    let Ok(Value::Object(details)) = serde_json::to_value(&failed) else {
        unreachable!("invariant: `hook_failed`'s details write as an object")
    };
    AttemptFailure::entered(HOOK_FAILED.name.to_owned(), retryable, message, details)
}

#[cfg(test)]
mod tests;
