//! First-party Collie raw JSON-RPC actionability driver (`#2440`): runs
//! Proving ground `actionability/*` tasks with the Guard on (`force: false`) or
//! Guard off (`force: true` on every action), submits each page to the Proving
//! ground oracle, and audits the Run's `trace/provenance.jsonl` for
//! `"action": "forced_action"` + `"unguarded": true` marks.
#![expect(
    clippy::disallowed_methods,
    reason = "benchmark adapter manages isolated temp homes, reads Run trace provenance.jsonl, and checks Chrome cache synchronously (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;

use goodfetch_counted_work::Row;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{CountingVfs, OracleSubmission, ROUTES, ToolStatus};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use url::Url;

use crate::ablation::collie::{CollieRow, run_in_memory_engine};
use crate::ablation::{check_rpc_ok, rpc_call};
use crate::adapter::{AdapterItem, AdapterTrialOutput, AdapterTrialSpec};
use crate::collie_actions::{
    ActionabilityPageResult, ActionabilityTaskPlan, COLLIE_ACTION_TIMEOUT_MS, CollieActionSummary,
    CollieGuardMode, CollieStep, audit_provenance_unguarded, collie_actionability_tasks,
};
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;

const COLLIE_ACTIONS_RUN_ID: &str = "collie-actions";
const COLLIE_DONE_WAIT_TIMEOUT_MS: u64 = 2_000;
const COLLIE_CLICKS_DONE_WAIT_TIMEOUT_MS: u64 = 5_000;

/// Installs a passive in-page `window.fetch` counter so after locator actions
/// complete, [`WAIT_FOR_EFFECTS_DONE_JS`] waits until every triggered `/effects`
/// POST has settled and `#done` reports `'done'` (or returns immediately in 0ms
/// when a Guard-off action triggered zero `/effects` fetches, avoiding fixed
/// sleep overhead and Guard-off timeout inflation).
const INSTALL_EFFECTS_TRACKER_JS: &str = r"() => {
  if (window.__gfEffects) return;
  const state = { started: 0, pending: 0, failed: 0, non2xx: 0, waiters: [] };
  const orig = window.fetch.bind(window);
  window.fetch = (...args) => {
    state.started += 1;
    state.pending += 1;
    const p = orig(...args);
    const settle = () => {
      state.pending -= 1;
      if (state.pending === 0) {
        queueMicrotask(() => {
          if (state.pending === 0) {
            for (const w of [...state.waiters]) w();
          }
        });
      }
    };
    p.then(
      (res) => {
        if (!res || !res.ok) state.non2xx += 1;
        settle();
      },
      () => {
        state.failed += 1;
        settle();
      },
    );
    return p;
  };
  window.__gfEffects = state;
}";

/// Bounded readiness wait for `#done` (`document.querySelector('#done')?.textContent === 'done'`)
/// and any in-flight `/effects` POSTs triggered by the page's handlers.
const WAIT_FOR_EFFECTS_DONE_JS: &str = r"({ timeoutMs, requireDone, expectedEffects }) => new Promise((resolve) => {
  const isDone = () => document.querySelector('#done')?.textContent === 'done';
  const state = window.__gfEffects;
  const allStarted = () => !state || state.started >= (expectedEffects || 0);
  const ready = () => isDone() && (!state || state.pending === 0) && allStarted();
  const snapshot = (ok) => ({
    ok,
    done: isDone(),
    started: state ? state.started : 0,
    pending: state ? state.pending : 0,
    failed: state ? state.failed : 0,
    non2xx: state ? state.non2xx : 0,
    count: document.querySelector('#count')?.textContent ?? null,
  });
  if (ready()) {
    resolve(snapshot(true));
    return;
  }
  if (!requireDone && state && state.started === 0) {
    resolve(snapshot(false));
    return;
  }
  let settled = false;
  const finish = (ok) => {
    if (settled) return;
    settled = true;
    clearTimeout(timer);
    if (observer) observer.disconnect();
    if (state) {
      const idx = state.waiters.indexOf(check);
      if (idx !== -1) state.waiters.splice(idx, 1);
    }
    resolve(snapshot(ok));
  };
  const check = () => {
    if (ready()) {
      finish(true);
    } else if (!requireDone && state && state.pending === 0) {
      queueMicrotask(() => {
        if (!state || state.pending === 0) finish(ready());
      });
    }
  };
  const doneEl = document.querySelector('#done');
  const observer = doneEl ? new MutationObserver(check) : null;
  if (observer && doneEl) {
    observer.observe(doneEl, { childList: true, characterData: true, subtree: true });
  }
  if (state) state.waiters.push(check);
  const timer = setTimeout(() => finish(ready()), timeoutMs);
  check();
})";

/// Executes a `"collie"` scenario trial over raw JSON-RPC against the local
/// Proving ground and pinned Chrome for Testing, auditing Provenance for
/// `unguarded: true` marks on every Guard-off action.
///
/// Symmetric collie-scenario lifecycle across Collie, Playwright, and Puppeteer:
/// keep the adapter process warm across `--warm` trials, but launch and close a
/// fresh browser instance per trial.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Collie actionability trial keeps task discovery, engine launch, JSON-RPC loop, oracle check, and Provenance audit cohesive"
)]
pub(super) fn execute_collie_actions_trial(
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
    ablation_row: CollieRow,
) -> Result<AdapterTrialOutput, MicroError> {
    let label = "compare/collie/actions";
    let browsers_root = super::resolve_verified_first_party_browsers_path(spec, label)?;

    let guard_mode = parse_guard_mode(spec);
    let action_timeout_ms = spec
        .extra
        .get("action_timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(COLLIE_ACTION_TIMEOUT_MS);
    let tasks = parse_task_plan(spec);

    let pg = ProvingGroundHandle::connect(pg_addr);
    let task_urls = fetch_proving_ground_task_urls(&pg)?;
    let mut resolved_plan: Vec<(ActionabilityTaskPlan, String)> = Vec::with_capacity(tasks.len());
    let mut hosts = BTreeSet::new();
    for task in tasks {
        let url = task_urls
            .get(&task.task)
            .cloned()
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("Proving ground /tasks did not list `{}`", task.task),
            })?;
        if let Ok(parsed) = Url::parse(&url)
            && let Some(host) = parsed.host_str()
        {
            hosts.insert(host.to_owned());
        }
        resolved_plan.push((task, url));
    }

    let mut host_ips = BTreeMap::new();
    for host in &hosts {
        let ip = super::resolve_scenario_site_ip(spec, host, pg_addr)?;
        host_ips.insert(host.clone(), ip);
    }
    let settings = build_collie_actions_settings(ablation_row, &host_ips, action_timeout_ms);

    let home_dir = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Collie actions trial".to_owned(),
        source,
    })?;
    let product_version = ProductVersion::parse("0.0.0").expect("invariant: literal version");
    let provenance_path = Home::new(home_dir.path().to_owned())
        .runs(&product_version)
        .join(COLLIE_ACTIONS_RUN_ID)
        .join(RUN_TRACE_PROVENANCE);

    let (page_outcomes, cdp_commands) = if let Some(shipped_bin) =
        super::spec_shipped_bin(spec, label)?
    {
        let outcomes = super::run_attached_engine(
            &shipped_bin,
            home_dir.path(),
            Some(&browsers_root),
            label,
            |stdout, stdin| {
                drive_collie_actions_jsonrpc(
                    stdout,
                    stdin,
                    &resolved_plan,
                    guard_mode,
                    &settings,
                    &pg,
                    label,
                )
            },
        )?;
        (outcomes, None)
    } else {
        let identity = goodfetch_engine::Identity {
            product: Product::Collie,
            product_version: product_version.clone(),
            channel: goodfetch_engine::Channel::CratesIo,
        };
        let composition = goodfetch_collie::composition();
        let metrics = Metrics::default();
        let work = metrics.counted_work().clone();
        let vfs = CountingVfs::register();
        let engine = goodfetch_engine::Engine::new(identity, &composition)
            .map(|e| e.with_metrics(metrics))
            .map_err(|err| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("Collie Engine::new failed: {err}"),
            })?;

        let mut env = BTreeMap::new();
        env.insert(
            OsString::from(BROWSERS_PATH_VARIABLE),
            browsers_root.as_os_str().to_os_string(),
        );
        let home = Home::new(home_dir.path().to_owned()).with_browsers_path(Some(browsers_root));

        let deps = goodfetch_engine::Dependencies {
            environment: env,
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home,
            clock: Clock::system(),
            entropy: Entropy::seeded(2440),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions {
                vfs: Some(vfs.name().to_owned()),
                work: work.clone(),
                ..RunStateOptions::default()
            },
            politeness: PolitenessOptions {
                vfs: Some(vfs.name().to_owned()),
                work: work.clone(),
                ..PolitenessOptions::default()
            },
        };

        let outcomes = run_in_memory_engine(
            engine,
            deps,
            label,
            "dialing linked Collie engine failed",
            |reader, writer| {
                drive_collie_actions_jsonrpc(
                    reader,
                    writer,
                    &resolved_plan,
                    guard_mode,
                    &settings,
                    &pg,
                    label,
                )
            },
        )?;
        let cdp_count = work.read(Row::CdpEncodes);
        (outcomes, (cdp_count > 0).then_some(cdp_count))
    };

    let resolved_provenance = find_provenance_path(&provenance_path, home_dir.path());
    let provenance_entries = read_provenance_jsonl(&resolved_provenance);
    let prov_audit = audit_provenance_unguarded(&provenance_entries);

    let actions_attempted: u64 = page_outcomes.iter().map(|p| p.actions_attempted).sum();
    let actions_succeeded: u64 = page_outcomes.iter().map(|p| p.actions_succeeded).sum();
    let pages_ran = page_outcomes.len() as u64;
    let pages_right = page_outcomes.iter().filter(|p| p.verified).count() as u64;

    let items: Vec<AdapterItem> = resolved_plan
        .iter()
        .map(|(_, url)| AdapterItem {
            url: url.clone(),
            status: 200,
            title: None,
            main_text: None,
            format: None,
            fields: None,
            script_marker: None,
            rendered_page: None,
            bytes: 0,
        })
        .collect();

    Ok(AdapterTrialOutput {
        ok: true,
        error: None,
        pages_fetched: pages_ran,
        items,
        browser_launched: true,
        elapsed_ms: 0.0,
        collie_actions: Some(CollieActionSummary {
            guard_mode,
            force: guard_mode.force(),
            actions_attempted,
            actions_succeeded,
            actionability_pages_ran: pages_ran,
            actionability_pages_right: pages_right,
            actionability_results: page_outcomes,
            provenance_unguarded_actions: Some(prov_audit.forced_unguarded_actions),
            provenance_forced_missing_unguarded: prov_audit.forced_missing_unguarded_mark,
            cdp_commands,
        }),
        delivery_timing: None,
        handler_calls: None,
        handled_mode: None,
        rendered_lifetime: None,
        container_pod: None,
    })
}

fn parse_guard_mode(spec: &AdapterTrialSpec) -> CollieGuardMode {
    if let Some(raw) = spec.extra.get("guard_mode").and_then(Value::as_str) {
        match raw {
            "guard-off" => return CollieGuardMode::GuardOff,
            "guard-on" => return CollieGuardMode::GuardOn,
            _ => {}
        }
    }
    if spec.extra.get("force").and_then(Value::as_bool) == Some(true) {
        CollieGuardMode::GuardOff
    } else {
        CollieGuardMode::GuardOn
    }
}

fn parse_task_plan(spec: &AdapterTrialSpec) -> Vec<ActionabilityTaskPlan> {
    spec.extra
        .get("plan")
        .and_then(|v| serde_json::from_value::<Vec<ActionabilityTaskPlan>>(v.clone()).ok())
        .filter(|tasks| !tasks.is_empty())
        .unwrap_or_else(collie_actionability_tasks)
}

fn fetch_proving_ground_task_urls(
    pg: &ProvingGroundHandle,
) -> Result<BTreeMap<String, String>, MicroError> {
    let payload: Value = pg.get_json(ROUTES.tasks)?;
    let mut urls = BTreeMap::new();
    if let Some(tasks) = payload.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            if let (Some(id), Some(start_url)) = (
                task.get("id").and_then(Value::as_str),
                task.get("start_url").and_then(Value::as_str),
            ) {
                urls.insert(id.to_owned(), start_url.to_owned());
            }
        }
    }
    Ok(urls)
}

fn build_collie_actions_settings(
    ablation_row: CollieRow,
    host_ips: &BTreeMap<String, String>,
    action_timeout_ms: u64,
) -> Value {
    let resolved = ablation_row.resolved_settings();
    let mut resolve = serde_json::Map::new();
    let mut private_ranges = Vec::with_capacity(host_ips.len());
    for (host, site_ip) in host_ips {
        resolve.insert(host.clone(), json!([site_ip]));
        private_ranges.push(host.clone());
    }

    // Per-call `force: true` explicitly controls Guard-off on every action (#2440);
    // Collie's RunTrace always writes `trace/provenance.jsonl` for forced actions
    // without requiring Foxhound's `provenance.log` setting.
    let mut settings = json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
        "filter_lists": resolved["filter_lists"],
        "consent": { "handling": resolved["consent.handling"] },
        "live_view": { "hiding": resolved["live_view.hiding"] },
        "security": {
            "raw_cdp_egress_proxy": resolved["security.raw_cdp_egress_proxy"],
        },
        "timeout": { "action": action_timeout_ms },
        "action": { "force": false },
    });
    if !resolved["session.page_check"].is_null() {
        settings["session"] = json!({ "page_check": resolved["session.page_check"] });
    }
    settings
}

async fn drive_collie_actions_jsonrpc<R, W>(
    reader: R,
    mut writer: W,
    plan: &[(ActionabilityTaskPlan, String)],
    guard_mode: CollieGuardMode,
    settings: &Value,
    pg: &ProvingGroundHandle,
    label: &str,
) -> Result<Vec<ActionabilityPageResult>, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut lines, mut next_id, page_id) =
        super::open_collie_run_page(reader, &mut writer, COLLIE_ACTIONS_RUN_ID, settings, label)
            .await?;

    let force = guard_mode.force();
    let mut results = Vec::with_capacity(plan.len());

    for (task_plan, url) in plan {
        results.push(
            run_actionability_page(
                &mut lines,
                &mut writer,
                &mut next_id,
                &page_id,
                task_plan,
                url,
                force,
                pg,
                label,
            )
            .await?,
        );
    }

    let finished = rpc_call(
        &mut lines,
        &mut writer,
        next_id,
        "run.finish",
        &json!({ "run_id": COLLIE_ACTIONS_RUN_ID }),
        label,
    )
    .await?;
    check_rpc_ok(&finished, "run.finish", label)?;

    let _ = writer.shutdown().await;
    Ok(results)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-page JSON-RPC driver threads stream handles, page id, task plan, force flag, and proving ground oracle"
)]
async fn run_actionability_page<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    page_id: &str,
    task_plan: &ActionabilityTaskPlan,
    url: &str,
    force: bool,
    pg: &ProvingGroundHandle,
    label: &str,
) -> Result<ActionabilityPageResult, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let navigated = rpc_call(
        lines,
        writer,
        *next_id,
        "page.goto",
        &json!({
            "page_id": page_id,
            "url": url,
            "wait_until": "load",
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&navigated, "page.goto", label)?;

    let installed = rpc_call(
        lines,
        writer,
        *next_id,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": INSTALL_EFFECTS_TRACKER_JS,
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&installed, "page.evaluate", label)?;

    let mut actions_attempted = 0_u64;
    let mut actions_succeeded = 0_u64;
    let mut tool_succeeded = true;
    let mut tool_error_code: Option<String> = None;

    for step in &task_plan.steps {
        actions_attempted = actions_attempted.saturating_add(1);
        let (method, params) = step_to_jsonrpc(page_id, step, force);
        let reply = rpc_call(lines, writer, *next_id, method, &params, label).await?;
        *next_id += 1;
        if reply.get("error").is_some() {
            tool_succeeded = false;
            tool_error_code = reply
                .pointer("/error/data/code")
                .and_then(Value::as_str)
                .map(str::to_owned);
            break;
        }
        actions_succeeded = actions_succeeded.saturating_add(1);
    }

    // Wait for `#done` and any in-flight `/effects` POSTs with a bounded timeout
    // when all actions succeeded, avoiding both fixed 40ms sleep overhead and
    // `actionability/26` `false_success` under the egress proxy.
    let is_clicks = task_plan.task == "actionability/26";
    let effects_wait_diag = if tool_succeeded {
        wait_for_page_effects_done(
            lines,
            writer,
            next_id,
            page_id,
            is_clicks,
            task_plan.steps.len(),
            label,
        )
        .await?
    } else {
        None
    };

    let submission = OracleSubmission {
        task: task_plan.task.clone(),
        status: if tool_succeeded {
            ToolStatus::Success
        } else {
            ToolStatus::Failure
        },
        records: Vec::new(),
        files: Vec::new(),
    };
    let (oracle_status, oracle_reply) = pg
        .post_json_async::<OracleSubmission, Value>(ROUTES.oracle, &submission)
        .await?;
    build_actionability_page_result(
        &task_plan.task,
        tool_succeeded,
        tool_error_code,
        actions_attempted,
        actions_succeeded,
        is_clicks,
        effects_wait_diag.as_deref(),
        oracle_status,
        &oracle_reply,
        label,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembles structured ActionabilityPageResult from tool reply and Proving ground /oracle response"
)]
fn build_actionability_page_result(
    task: &str,
    tool_succeeded: bool,
    tool_error_code: Option<String>,
    actions_attempted: u64,
    actions_succeeded: u64,
    is_clicks: bool,
    effects_wait_diag: Option<&str>,
    oracle_status: u16,
    oracle_reply: &Value,
    label: &str,
) -> Result<ActionabilityPageResult, MicroError> {
    let raw_outcome = oracle_reply.get("outcome").and_then(Value::as_str);
    let known_outcome = matches!(
        raw_outcome,
        Some("verified" | "failed" | "false_success" | "incomplete")
    );
    let oracle_observation_valid = (200..300).contains(&oracle_status) && known_outcome;
    let oracle_observation_error = (!oracle_observation_valid).then(|| {
        format!("Proving ground /oracle returned HTTP {oracle_status} with outcome {raw_outcome:?}")
    });
    let oracle_outcome = raw_outcome.unwrap_or("unknown").to_owned();
    let verified = oracle_observation_valid && oracle_outcome == "verified";
    let oracle_missing_effects = oracle_reply
        .get("missing_effects")
        .and_then(Value::as_array)
        .map_or(0, |a| a.len() as u64);
    let oracle_extra_effects = oracle_reply
        .get("extra_effects")
        .and_then(Value::as_array)
        .map_or(0, |a| a.len() as u64);
    let oracle_findings = oracle_reply
        .get("findings")
        .and_then(Value::as_array)
        .map_or(0, |a| a.len() as u64);

    if is_clicks
        && !verified
        && let Some(wait_diag) = effects_wait_diag
    {
        return Err(incomplete_clicks_verification_error(
            label,
            task,
            &oracle_outcome,
            wait_diag,
            oracle_reply,
        ));
    }

    Ok(ActionabilityPageResult {
        task: task.to_owned(),
        tool_succeeded,
        oracle_outcome,
        verified,
        actions_attempted,
        actions_succeeded,
        tool_error_code,
        oracle_observation_valid,
        oracle_observation_error,
        oracle_missing_effects,
        oracle_extra_effects,
        oracle_findings,
        initiated_navigation: None,
        navigation_committed: None,
        unique_target_enforced: None,
    })
}

async fn wait_for_page_effects_done<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    page_id: &str,
    require_done: bool,
    step_count: usize,
    label: &str,
) -> Result<Option<String>, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let waited = rpc_call(
        lines,
        writer,
        *next_id,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": WAIT_FOR_EFFECTS_DONE_JS,
            "arg": {
                "timeoutMs": if require_done {
                    COLLIE_CLICKS_DONE_WAIT_TIMEOUT_MS
                } else {
                    COLLIE_DONE_WAIT_TIMEOUT_MS
                },
                "requireDone": require_done,
                "expectedEffects": if require_done { step_count } else { 0 },
            },
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&waited, "page.evaluate", label)?;
    Ok(incomplete_effects_wait_diagnostic(&waited, require_done))
}

fn incomplete_clicks_verification_error(
    label: &str,
    task: &str,
    oracle_outcome: &str,
    wait_diag: &str,
    oracle_reply: &Value,
) -> MicroError {
    MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!(
            "{task} failed oracle verification (outcome={oracle_outcome}, {wait_diag}, missing_effects={:?}, extra_effects={:?}, findings={:?})",
            oracle_reply.get("missing_effects"),
            oracle_reply.get("extra_effects"),
            oracle_reply.get("findings"),
        ),
    }
}

fn incomplete_effects_wait_diagnostic(waited: &Value, require_done: bool) -> Option<String> {
    let stats = waited.pointer("/result/value")?;
    let ok = stats.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let failed = stats.get("failed").and_then(Value::as_u64).unwrap_or(0);
    let non2xx = stats.get("non2xx").and_then(Value::as_u64).unwrap_or(0);
    if (require_done && !ok) || failed > 0 || non2xx > 0 {
        let done = stats.get("done").and_then(Value::as_bool).unwrap_or(false);
        let started = stats.get("started").and_then(Value::as_u64).unwrap_or(0);
        let pending = stats.get("pending").and_then(Value::as_u64).unwrap_or(0);
        let count = stats
            .get("count")
            .and_then(Value::as_str)
            .unwrap_or("<none>");
        Some(format!(
            "effects_wait={{ok={ok}, done={done}, started={started}, pending={pending}, failed={failed}, non2xx={non2xx}, count={count}}}"
        ))
    } else {
        None
    }
}

fn step_to_jsonrpc(page_id: &str, step: &CollieStep, force: bool) -> (&'static str, Value) {
    match step {
        CollieStep::Click { selector } => {
            let mut params = json!({
                "locator": { "page_id": page_id, "selector": selector },
            });
            if force {
                params["force"] = Value::Bool(true);
            }
            ("locator.click", params)
        }
        CollieStep::Fill { selector, value } => {
            let mut params = json!({
                "locator": { "page_id": page_id, "selector": selector },
                "value": value,
            });
            if force {
                params["force"] = Value::Bool(true);
            }
            ("locator.fill", params)
        }
        CollieStep::Press { selector, key } => {
            let mut params = json!({
                "locator": { "page_id": page_id, "selector": selector },
                "key": key,
            });
            if force {
                params["force"] = Value::Bool(true);
            }
            ("locator.press", params)
        }
    }
}

fn find_provenance_path(primary: &Path, home_root: &Path) -> std::path::PathBuf {
    if primary.is_file() {
        return primary.to_path_buf();
    }
    // Shipped binaries with a non-0.0.0 major version store runs under `<home>/v<N>/runs/...`.
    let mut stack = vec![home_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) == Some(COLLIE_ACTIONS_RUN_ID) {
                    let candidate = path.join(RUN_TRACE_PROVENANCE);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
                stack.push(path);
            }
        }
    }
    primary.to_path_buf()
}

fn read_provenance_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}
