//! Settings-named process-Plugin Hooks (`hooks` setting) and Timeline
//! recording for crawl Hook calls (ADRs 0102 and 0104).

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::plugin_kinds::hook::{HookDriver, hook_failed};
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::run_trace::{HookTimelineEntry, RunTrace, extract_exception_from_details};
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::RunSettings;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::plugin::HookStageName;
use goodfetch_protocol::plugin::hook::{HOOKS, HookCallParams, HookEntry};
use goodfetch_protocol::run_trace::TimelineException;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer,
};
use serde_json::Value;

use super::HookTarget;
use crate::delivery::attempt::{Answer, failed};

/// Maps a [`CrawlHookStage`] to its catalog [`HookStageName`].
fn stage_name(stage: &CrawlHookStage) -> Option<HookStageName> {
    match stage {
        CrawlHookStage::Unknown(_) => None,
        known => serde_json::from_value(Value::String(known.as_str().to_owned())).ok(),
    }
}

fn script_hook_unavailable(name: &str, stage: &CrawlHookStage) -> CallError {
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

fn map_settings_hook_error(stage_id: &HookStageName, name: &str, error: CallError) -> CallError {
    if matches!(
        error.code(),
        "deadline_exceeded" | "limit_reached" | "hook_failed"
    ) {
        error
    } else {
        hook_failed(
            stage_id,
            name,
            "PluginHookError",
            error.message(),
            Some(error.code().to_owned()),
        )
    }
}

/// Input fields for recording one Hook call on the Run trace Timeline.
pub(super) struct HookTimelineCall<'a> {
    pub(super) stage: &'a CrawlHookStage,
    pub(super) name: &'a str,
    pub(super) page_id: Option<&'a str>,
    pub(super) url: &'a str,
    pub(super) duration_ms: u64,
    pub(super) outcome: &'a str,
    pub(super) exception: Option<TimelineException>,
}

/// Records one Hook call on the Run trace Timeline when the Timeline is active.
pub(super) async fn record_hook_timeline(trace: &RunTrace, call: HookTimelineCall<'_>) {
    if !trace.is_timeline_active() {
        return;
    }
    let _ = trace
        .record_hook_call(HookTimelineEntry {
            stage: call.stage.as_str().to_owned(),
            name: call.name.to_owned(),
            page_id: call.page_id.map(str::to_owned),
            url: Some(call.url.to_owned()),
            duration_ms: Some(call.duration_ms),
            outcome: call.outcome.to_owned(),
            exception: call.exception,
            message: None,
        })
        .await;
}

/// Runs settings-named process-Plugin Hooks (`hooks` setting) for `stage` in
/// layer order before the crawl's Hooks in code (ADR 0104).
pub(in crate::delivery::attempt) async fn run_settings_hooks<'a>(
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
            return Err(failed(&script_hook_unavailable(&entry.name, stage)));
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
        let started = clock.now();
        let outcome = HookDriver::new(&entry.name, &hook, &accounts, &clock, deadline)
            .call(&params, None)
            .await;
        let duration_ms = u64::try_from(clock.now().saturating_duration_since(started).as_millis())
            .unwrap_or(u64::MAX);
        match outcome {
            Ok(()) => {
                record_hook_timeline(
                    target.run.trace(),
                    HookTimelineCall {
                        stage,
                        name: &entry.name,
                        page_id: page_id.map(|id| id.0.as_str()),
                        url,
                        duration_ms,
                        outcome: "ok",
                        exception: None,
                    },
                )
                .await;
            }
            Err(error) => {
                let mapped = map_settings_hook_error(&stage_id, &entry.name, error);
                let exception = mapped
                    .details()
                    .and_then(|details| extract_exception_from_details(details, mapped.message()));
                record_hook_timeline(
                    target.run.trace(),
                    HookTimelineCall {
                        stage,
                        name: &entry.name,
                        page_id: page_id.map(|id| id.0.as_str()),
                        url,
                        duration_ms,
                        outcome: mapped.code(),
                        exception,
                    },
                )
                .await;
                return Err(failed(&mapped));
            }
        }
    }
    Ok(())
}
