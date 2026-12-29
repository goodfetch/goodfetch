//! Process-Plugin Hooks around Collie main-frame navigations (ADRs 0033, 0088
//! and 0104; issue 954): runs `hooks` entries for `before_navigation`,
//! `after_navigation` and `page_ready` in resolved layer order (Operator policy
//! first, run layer last), with `{ page, url, run }` context and zero work when
//! `hooks` is empty so `C4.detection_reads` and `C4.compilations` stay at their
//! register figures.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use goodfetch_engine::CallError;
use goodfetch_engine::plugin_host::instance::PageCallBack;
use goodfetch_engine::plugin_kinds::hook::{HookDriver, ProcessHook, hook_deadline, hook_failed};
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::effect::UncertainReason;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::functions::{EvaluateParams, World};
use goodfetch_protocol::plugin::HookStageName;
use goodfetch_protocol::plugin::hook::{HOOKS, HookCallParams, HookEntry};
use goodfetch_protocol::plugin::net::PLUGIN_CALL_BACK_REFUSED;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer,
};
use serde_json::{Value, json};
use url::Url;

use crate::cdp::CdpPage;
use crate::page_functions;
use crate::page_reads;
use crate::sessions::{OpenPage, PageEvent};
use crate::trace;

/// Fast-path check: whether `resolved` declares at least one Hook entry.
/// When `false`, navigation performs zero Hook allocations, lookups or calls.
#[must_use]
pub(super) fn has_any(resolved: Option<&Resolved>) -> bool {
    resolved
        .and_then(|resolved| resolved.effective(&HOOKS))
        .and_then(|effective| effective.value.as_array())
        .is_some_and(|entries| !entries.is_empty())
}

/// Returns the resolved `hooks` entries scoped to `stage`, in layer order.
fn entries_for_stage(resolved: Option<&Resolved>, stage: &HookStageName) -> Vec<HookEntry> {
    let Some(entries) = resolved
        .and_then(|resolved| resolved.effective(&HOOKS))
        .and_then(|effective| effective.value.as_array())
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|raw| HookEntry::read(raw).ok())
        .filter(|entry| entry.stage == *stage)
        .collect()
}

/// Runs every settings-named Hook registered for `stage` around a main-frame
/// navigation of `page_id` in layer order (`hook_dispatch`, ADR 0104).
///
/// # Errors
///
/// Fails at the first Hook that refuses to start, times out past
/// `timeout.hook` (`deadline_exceeded`), or raises (`hook_failed`).
pub(super) async fn dispatch(
    page_id: &PageId,
    page: &OpenPage,
    stage: HookStageName,
    url: Option<&str>,
) -> Result<(), CallError> {
    let settings = page.run.identity.settings().map(RunSettings::resolved);
    let entries = entries_for_stage(settings, &stage);
    if entries.is_empty() {
        return Ok(());
    }
    let clock = page.run.identity.clock();
    let deadline = hook_deadline(settings);
    let accounts = RunAccounts {
        identity: &page.run.identity,
        charging: &page.run.charging,
        trace: &page.run.trace,
    };
    let current_url = url
        .and_then(|raw| Url::parse(raw).ok())
        .unwrap_or_else(|| Url::parse("about:blank").expect("invariant: valid about:blank URL"));
    for entry in entries {
        let Some(plugin_name) = entry.plugin.as_deref() else {
            return Err(script_hook_unavailable(&entry.name, stage));
        };
        let hook = page
            .run
            .plugins
            .hook_for_run(
                plugin_name,
                &entry.name,
                &stage,
                settings,
                page.run.keys.secrets(),
            )
            .await
            .map_err(|error| match error {
                StartError::Refused(error) => error,
                StartError::Secret(error) => secret_error(&error),
            })?;
        let callback: Arc<dyn PageCallBack> = Arc::new(HookPageCallBack {
            page_id: page_id.clone(),
            page: page.clone(),
            stage,
            current_url: current_url.clone(),
            hook: hook.clone(),
            logged_in: page.page_check.login.holds_login(),
        });
        let params = HookCallParams {
            stage,
            page: Some(page_id.clone()),
            url: url.map(str::to_owned),
            run: page.run.identity.id().clone(),
        };
        let started = clock.now();
        let outcome = HookDriver::new(&entry.name, &hook, &accounts, &clock, &deadline)
            .call(&params, Some(callback))
            .await;
        let duration_ms = u64::try_from(clock.now().saturating_duration_since(started).as_millis())
            .unwrap_or(u64::MAX);
        trace::provenance(
            &page.run.trace,
            json!({
                "action": "hook_call",
                "hook": entry.name,
                "plugin": plugin_name,
                "stage": stage.as_str(),
                "page_id": page_id.0,
                "outcome": if outcome.is_ok() { "ok" } else { "failed" },
            }),
        )
        .await;
        let mapped = outcome.map_err(|error| map_page_hook_error(stage, &entry.name, error));
        record_page_hook_timeline(
            &page.run.trace,
            page_id,
            stage,
            &entry.name,
            url,
            duration_ms,
            &mapped,
        )
        .await;
        mapped?;
    }
    Ok(())
}

fn script_hook_unavailable(name: &str, stage: HookStageName) -> CallError {
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "Hook `{name}` at stage `{}` uses a Script Hook, which this engine does not build yet (`script_hooks`)",
            stage.as_str()
        ),
        &CapabilityUnavailableDetails {
            key: HOOKS.name.to_owned(),
            layer: SettingsLayer::Run,
            kind: "script_hooks".to_owned(),
            fix: "name a process Plugin with `plugin` instead of `script`".to_owned(),
        },
    )
}

fn map_page_hook_error(stage: HookStageName, name: &str, error: CallError) -> CallError {
    if matches!(
        error.code(),
        "deadline_exceeded" | "limit_reached" | "hook_failed"
    ) {
        error
    } else {
        hook_failed(
            &stage,
            name,
            "HookError",
            error.message(),
            Some(error.code().to_owned()),
        )
    }
}

async fn record_page_hook_timeline(
    trace: &goodfetch_engine::run_trace::RunTrace,
    page_id: &PageId,
    stage: HookStageName,
    name: &str,
    url: Option<&str>,
    duration_ms: u64,
    mapped: &Result<(), CallError>,
) {
    if !trace.is_timeline_active() {
        return;
    }
    let (timeline_outcome, exception) = match mapped {
        Ok(()) => ("ok".to_owned(), None),
        Err(error) => {
            let exception = error.details().and_then(|details| {
                goodfetch_engine::run_trace::extract_exception_from_details(
                    details,
                    error.message(),
                )
            });
            (error.code().to_owned(), exception)
        }
    };
    let _ = trace
        .record_hook_call(goodfetch_engine::run_trace::HookTimelineEntry {
            stage: stage.as_str().to_owned(),
            name: name.to_owned(),
            page_id: Some(page_id.0.clone()),
            url: url.map(str::to_owned),
            duration_ms: Some(duration_ms),
            outcome: timeline_outcome,
            exception,
            message: None,
        })
        .await;
}

/// Executes `page.*` / `locator.*` callbacks from one in-flight Hook call on
/// its active page, holding every call to page scope, logged-in Session
/// request protection, and `EffectsGate`.
struct HookPageCallBack {
    page_id: PageId,
    page: OpenPage,
    stage: HookStageName,
    current_url: Url,
    hook: ProcessHook,
    logged_in: bool,
}

impl std::fmt::Debug for HookPageCallBack {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HookPageCallBack")
            .field("page_id", &self.page_id.0)
            .field("stage", &self.stage.as_str())
            .finish_non_exhaustive()
    }
}

impl PageCallBack for HookPageCallBack {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, CallError>> {
        Box::pin(async move {
            if let Some(asked_page) = params.get("page_id").and_then(Value::as_str)
                && asked_page != self.page_id.0
            {
                return Err(call_back_refused(&format!(
                    "a Hook on page `{}` cannot act on another page `{asked_page}`",
                    self.page_id.0
                )));
            }
            if self.logged_in && is_request_mutating(method) {
                return Err(call_back_refused(&format!(
                    "a Hook cannot call `{method}` to change a logged-in Session's requests"
                )));
            }
            let effect_entry = if is_hook_safe_page_op(method) {
                None
            } else {
                self.hook
                    .authorize_page_call(method, self.stage, self.logged_in, &self.current_url)
                    .await?
            };
            let result = self.execute(method, params).await;
            if let Some(entry) = effect_entry {
                match &result {
                    Ok(_) => {
                        let _ = entry.done().await;
                    }
                    Err(_) => {
                        entry.uncertain(UncertainReason::FailedAfterSend).await;
                    }
                }
            }
            result
        })
    }
}

impl HookPageCallBack {
    async fn execute(&self, method: &str, params: Value) -> Result<Value, CallError> {
        match method {
            "page.set_cookie" => self.set_cookie(params).await,
            "page.block_url" => self.block_url(&params),
            "page.evaluate" => self.evaluate(params).await,
            "page.body" => {
                let document = page_reads::document(
                    &CdpPage::of(&self.page.driver),
                    self.page.run.identity.settings(),
                )
                .await?;
                Ok(json!({ "url": document.url, "html": &*document.html }))
            }
            other => Err(call_back_refused(&format!(
                "the Hook stage `{}` does not serve `{other}`",
                self.stage.as_str()
            ))),
        }
    }

    async fn set_cookie(&self, params: Value) -> Result<Value, CallError> {
        let name = required_str(&params, "name", "page.set_cookie")?;
        let value = required_str(&params, "value", "page.set_cookie")?;
        let (url, domain) = validate_cookie_scope(
            &self.current_url,
            params.get("url").and_then(Value::as_str),
            params.get("domain").and_then(Value::as_str),
        )?;
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.page
            .driver
            .set_cookie(name, value, Some(url), domain, path, "page.set_cookie")
            .await?;
        Ok(json!({}))
    }

    fn block_url(&self, params: &Value) -> Result<Value, CallError> {
        let pattern = required_str(params, "url", "page.block_url")?;
        self.page.owner.block_url(&pattern)?;
        Ok(json!({}))
    }

    async fn evaluate(&self, mut params: Value) -> Result<Value, CallError> {
        if let Some(object) = params.as_object_mut() {
            object
                .entry("page_id".to_owned())
                .or_insert_with(|| json!(self.page_id.0));
        }
        let parsed: EvaluateParams = serde_json::from_value(params).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("the params of `page.evaluate` cannot be read: {error}"),
            )
        })?;
        let prepared =
            page_functions::prepare(&parsed.function, parsed.arg.as_ref(), World::Isolated);
        let returns = self
            .page
            .life
            .call(PageEvent::Read, async {
                self.page
                    .owner
                    .reads()
                    .await?
                    .evaluate(&prepared, "page.evaluate")
                    .await
            })
            .await?;
        let evaluated = page_functions::answered(returns, (Form::Rust, "page.evaluate"))?;
        serde_json::to_value(evaluated).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("`page.evaluate` result could not encode: {error}"),
            )
        })
    }
}

/// Whether `method` is a built-in page-hook action (`page.set_cookie` or
/// `page.block_url`) scoped to non-logged-in Sessions without requiring
/// `page_script` or `effects` grants.
fn is_hook_safe_page_op(method: &str) -> bool {
    matches!(method, "page.set_cookie" | "page.block_url")
}

/// Whether `method` alters outgoing browser requests or cookies, which a Hook
/// must never do on a logged-in Session (ADR 0088, issue 954).
fn is_request_mutating(method: &str) -> bool {
    matches!(
        method,
        "page.set_cookie" | "page.block_url" | "page.route" | "page.add_init_script"
    )
}

fn required_str(params: &Value, field: &str, method: &str) -> Result<String, CallError> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("`{method}` requires a non-empty string `{field}`"),
            )
        })
}

fn call_back_refused(message: &str) -> CallError {
    CallError::new(&PLUGIN_CALL_BACK_REFUSED, message, &())
}

/// Validates that `page.set_cookie`'s target `url` and `domain` stay within the
/// current page's `http`/`https` host (or registrable domain for `domain`),
/// preventing a Hook on an unauthenticated page from injecting cookies onto
/// another origin or domain in the browser context.
fn validate_cookie_scope(
    current_url: &Url,
    requested_url: Option<&str>,
    requested_domain: Option<&str>,
) -> Result<(String, Option<String>), CallError> {
    if !matches!(current_url.scheme(), "http" | "https") {
        return Err(call_back_refused(&format!(
            "`page.set_cookie` requires an `http` or `https` current page URL, not `{}`",
            current_url.scheme()
        )));
    }
    let Some(current_host) = current_url.host_str() else {
        return Err(call_back_refused(
            "`page.set_cookie` requires a current page URL with a host",
        ));
    };
    let effective_url = match requested_url {
        Some(raw) => {
            let parsed = Url::parse(raw).map_err(|_| {
                call_back_refused(&format!(
                    "`page.set_cookie` refused invalid cookie URL `{raw}`"
                ))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(call_back_refused(&format!(
                    "`page.set_cookie` refused non-http(s) cookie URL `{raw}`"
                )));
            }
            let Some(target_host) = parsed.host_str() else {
                return Err(call_back_refused(&format!(
                    "`page.set_cookie` refused cookie URL `{raw}` without a host"
                )));
            };
            if !target_host.eq_ignore_ascii_case(current_host) {
                return Err(call_back_refused(&format!(
                    "`page.set_cookie` refused cross-host URL `{raw}` from page host `{current_host}`"
                )));
            }
            parsed.to_string()
        }
        None => current_url.to_string(),
    };
    let effective_domain = match requested_domain {
        Some(raw) => {
            let bare = raw.strip_prefix('.').unwrap_or(raw);
            if bare.is_empty() || !cookie_domain_matches_host(bare, current_host) {
                return Err(call_back_refused(&format!(
                    "`page.set_cookie` refused cross-domain cookie `{raw}` from page host `{current_host}`"
                )));
            }
            Some(raw.to_owned())
        }
        None => None,
    };
    Ok((effective_url, effective_domain))
}

/// Returns `true` when `cookie_domain` (without leading `.`) is either an exact
/// match for `current_host` or a non-public-suffix parent domain of
/// `current_host` sharing its registrable domain.
fn cookie_domain_matches_host(cookie_domain: &str, current_host: &str) -> bool {
    let cookie_lower = cookie_domain.to_ascii_lowercase();
    let host_lower = current_host.to_ascii_lowercase();
    if cookie_lower == host_lower {
        return true;
    }
    let Some(prefix) = host_lower.strip_suffix(&cookie_lower) else {
        return false;
    };
    if !prefix.ends_with('.') {
        return false;
    }
    match (
        psl::domain(host_lower.as_bytes()),
        psl::domain(cookie_lower.as_bytes()),
    ) {
        (Some(host_reg), Some(cookie_reg)) => host_reg.as_bytes() == cookie_reg.as_bytes(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_cookie_scope_allows_same_host_and_registrable_parent_and_refuses_cross_domain() {
        let current = Url::parse("https://www.shop.example.com/checkout").unwrap();
        assert!(validate_cookie_scope(&current, None, None).is_ok());
        assert!(
            validate_cookie_scope(&current, Some("https://www.shop.example.com/cart"), None)
                .is_ok()
        );
        assert!(validate_cookie_scope(&current, None, Some(".example.com")).is_ok());
        assert!(validate_cookie_scope(&current, None, Some("www.shop.example.com")).is_ok());

        for (url, domain) in [
            (Some("https://bank.example.org/"), None),
            (Some("https://other.example.com/"), None),
            (Some("file:///etc/passwd"), None),
            (None, Some("bank.example.org")),
            (None, Some(".com")),
            (None, Some("notshop.example.com")),
        ] {
            let err = validate_cookie_scope(&current, url, domain).unwrap_err();
            assert_eq!(
                err.code(),
                PLUGIN_CALL_BACK_REFUSED.name,
                "{url:?} {domain:?}"
            );
        }

        let blank = Url::parse("about:blank").unwrap();
        let err =
            validate_cookie_scope(&blank, Some("https://bank.example.org/"), None).unwrap_err();
        assert_eq!(err.code(), PLUGIN_CALL_BACK_REFUSED.name);
    }
}
