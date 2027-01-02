//! First-party Collie and Foxhound Level 3 anti-bot `W8` workload cell driver
//! (ADR 0025, ADR 0035, ADR 0150; Spec #4667, ticket #4675).
//!
//! Drives real `goodfetch-collie` and `goodfetch-foxhound` engines (linked
//! in-memory or attached binary, cold or warm) across Proving ground Rung 1
//! (`*.access.test`) and Rung 2 (`challenges.test`) tasks using `page.goto`
//! (`wait_until = "load"`) + `page.wait_for_load_state` (`state = "networkidle"`)
//! and raw DOM `page.formats` extraction without turning on CDP `Runtime` on
//! detector pages.
#![expect(
    clippy::disallowed_methods,
    reason = "first-party benchmark adapter manages temp homes and wall clocks synchronously (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::time::Instant;

use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::{Channel, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_test_support::CountingVfs;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::ablation::collie::CollieRow;
use crate::ablation::{check_rpc_ok, rpc_call};
use crate::adapter::{AdapterItem, AdapterTrialOutput, AdapterTrialSpec, DeliveryTiming};
use crate::antibot_w8::{
    AccessMode, BuildAgeLevel, FingerprintMethod, W8_BUILD_AGE_AS_OF, W8AccessDimensions,
    W8TaskPlan, claimed_browser_from_version_string, grade_build_age, grade_build_age_on,
    resolve_dimensions_from_extra,
};
use crate::competitor::GuaranteeAxis;
use crate::schema::MicroError;
use crate::witness::antibot_w8::resolve_w8_plan_from_spec;

const W8_RUN_ID_PREFIX: &str = "compare-w8";

/// Extracts every `<article class="record" data-id="...">...<span class="code">...</span>...</article>`
/// record from raw Proving ground `access` family HTML without executing JavaScript.
#[must_use]
pub(super) fn parse_w8_html_records(html: &str) -> Vec<Value> {
    let mut records = Vec::new();
    let mut cursor = html;
    while let Some(article_idx) = cursor.find("<article") {
        let after_article = &cursor[article_idx..];
        let Some(open_end) = after_article.find('>') else {
            break;
        };
        let open_tag = &after_article[..=open_end];
        let after_open = &after_article[open_end + 1..];
        let Some(close_idx) = after_open.find("</article>") else {
            break;
        };
        let body = &after_open[..close_idx];
        if open_tag.contains("record")
            && let Some(id) = extract_attr(open_tag, "data-id")
            && let Some(code) = extract_span_by_class(body, "code")
        {
            records.push(json!({ "id": id, "code": code }));
        }
        cursor = &after_open[close_idx + "</article>".len()..];
    }
    records
}

/// Extracts the `<time datetime="YYYY-MM-DD">` grading date from Proving ground's
/// `/version` page HTML when present.
#[must_use]
pub(super) fn parse_version_as_of_date(html: &str) -> Option<&str> {
    let time_idx = html.find("<time")?;
    let after_time = &html[time_idx..];
    let open_end = after_time.find('>')?;
    let open_tag = &after_time[..=open_end];
    extract_attr(open_tag, "datetime").filter(|d| !d.trim().is_empty())
}

fn extract_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{attr}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn extract_span_by_class<'a>(html: &'a str, class_name: &str) -> Option<&'a str> {
    let mut cursor = html;
    while let Some(span_idx) = cursor.find("<span") {
        let after_span = &cursor[span_idx..];
        let open_end = after_span.find('>')?;
        let open_tag = &after_span[..=open_end];
        let after_open = &after_span[open_end + 1..];
        let close_idx = after_open.find("</span>")?;
        if extract_attr(open_tag, "class")
            .is_some_and(|classes| classes.split_whitespace().any(|c| c == class_name))
        {
            return Some(after_open[..close_idx].trim());
        }
        cursor = &after_open[close_idx + "</span>".len()..];
    }
    None
}

/// Resolves the W8 arm name and effective [`W8AccessDimensions`] for a first-party trial.
#[must_use]
pub(super) fn resolve_first_party_w8_dimensions(
    default_arm: &str,
    spec: &AdapterTrialSpec,
) -> W8AccessDimensions {
    let arm = spec
        .extra
        .get("w8_arm")
        .or_else(|| spec.extra.get("arm"))
        .and_then(Value::as_str)
        .unwrap_or(default_arm);
    resolve_dimensions_from_extra(arm, spec.guarantee_axis, &spec.extra)
}

/// Builds canonical Goodfetch `run.start` settings JSON for a first-party W8 trial.
///
/// Respects `crates/goodfetch-page/src/access_mode.rs` invariants:
/// - `stealth.fingerprint_method` uses `"js_injection"` (underscore) for `JsInjection`.
/// - `FingerprintMethod::Engine` omits `stealth.fingerprint_method` so the engine
///   opens cleanly with its built-in fallback to `"basic"` instead of refusing
///   with `EngineUnavailable`.
/// - `AccessMode::Standard` omits the `stealth` object completely so no masking
///   key appears beside `browser.access_mode: "standard"`.
pub(super) fn build_w8_settings_json(
    ablation_row: CollieRow,
    host_ips: &BTreeMap<String, String>,
    dims: &W8AccessDimensions,
    spec: &AdapterTrialSpec,
) -> Result<Value, MicroError> {
    let resolved = ablation_row.resolved_settings();
    let mut resolve = serde_json::Map::new();
    let mut hosts = Vec::with_capacity(host_ips.len());
    for (host, ip) in host_ips {
        resolve.insert(host.clone(), json!([ip]));
        hosts.push(host.clone());
    }

    let mut settings = serde_json::Map::new();
    settings.insert("network".to_owned(), json!({ "resolve": resolve }));
    settings.insert(
        "egress".to_owned(),
        json!({ "private_ranges": hosts, "offline": true }),
    );
    settings.insert("browser_cache".to_owned(), json!({ "read_only": true }));
    settings.insert("filter_lists".to_owned(), resolved["filter_lists"].clone());
    settings.insert(
        "consent".to_owned(),
        json!({ "handling": resolved["consent.handling"] }),
    );
    settings.insert(
        "live_view".to_owned(),
        json!({ "hiding": resolved["live_view.hiding"] }),
    );
    settings.insert(
        "security".to_owned(),
        json!({
            "raw_cdp_egress_proxy": resolved["security.raw_cdp_egress_proxy"],
        }),
    );
    settings.insert(
        "action".to_owned(),
        json!({ "force": resolved["action.force"] }),
    );
    if !resolved["session.page_check"].is_null() {
        settings.insert(
            "session".to_owned(),
            json!({ "page_check": resolved["session.page_check"] }),
        );
    }

    match dims.access_mode {
        AccessMode::Stealth => {
            settings.insert("browser".to_owned(), json!({ "access_mode": "stealth" }));
            match dims.fingerprint_method {
                FingerprintMethod::Basic => {
                    settings.insert(
                        "stealth".to_owned(),
                        json!({ "fingerprint_method": "basic" }),
                    );
                }
                FingerprintMethod::JsInjection => {
                    settings.insert(
                        "stealth".to_owned(),
                        json!({ "fingerprint_method": "js_injection" }),
                    );
                }
                FingerprintMethod::None => {
                    settings.insert(
                        "stealth".to_owned(),
                        json!({ "fingerprint_method": "none" }),
                    );
                }
                FingerprintMethod::Engine => {
                    // Omit explicit `stealth.fingerprint_method = "engine"` so the engine
                    // opens cleanly via its ADR 0035 fallback to `basic` without returning
                    // `EngineUnavailable`.
                }
            }
        }
        AccessMode::Standard => {
            settings.insert("browser".to_owned(), json!({ "access_mode": "standard" }));
        }
        AccessMode::Identified => {
            let signing_key = spec
                .extra
                .get("identified_signing_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let signature_agent = spec
                .extra
                .get("identified_signature_agent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (Some(key), Some(agent)) = (signing_key, signature_agent) else {
                return Err(MicroError::WorkerFailed {
                    brick: "first_party/w8_antibot".to_owned(),
                    detail: "W8 AccessMode::Identified requires non-empty `identified_signing_key` and `identified_signature_agent` in spec.extra (refusing silent downgrade to standard)".to_owned(),
                });
            };
            settings.insert("browser".to_owned(), json!({ "access_mode": "identified" }));
            settings.insert(
                "identified".to_owned(),
                json!({
                    "signing_key": key,
                    "signature_agent": agent,
                }),
            );
        }
    }

    Ok(Value::Object(settings))
}

pub(super) struct PreparedW8Plan {
    pub(super) plan: Vec<W8TaskPlan>,
    pub(super) port: u16,
    pub(super) timeout_ms: u64,
    pub(super) dims: W8AccessDimensions,
    pub(super) settings: Value,
    pub(super) task_url_overrides: BTreeMap<String, String>,
}

pub(super) fn prepare_first_party_w8_plan(
    default_arm: &str,
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
    ablation_row: CollieRow,
) -> Result<PreparedW8Plan, MicroError> {
    let plan = resolve_w8_plan_from_spec(spec);
    let dims = resolve_first_party_w8_dimensions(default_arm, spec);
    let mut hosts = BTreeSet::new();
    for task in &plan {
        hosts.insert(task.host.clone());
    }
    let mut host_ips = BTreeMap::new();
    for host in hosts {
        let ip = super::resolve_scenario_site_ip(spec, &host, pg_addr)?;
        host_ips.insert(host, ip);
    }
    let settings = build_w8_settings_json(ablation_row, &host_ips, &dims, spec)?;
    let task_url_overrides = spec
        .extra
        .get("w8_task_urls")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|url| (k.clone(), url.to_owned())))
                .collect()
        })
        .unwrap_or_default();

    Ok(PreparedW8Plan {
        plan,
        port: pg_addr.port(),
        timeout_ms: spec.timeout_ms.max(1),
        dims,
        settings,
        task_url_overrides,
    })
}

/// Executes a W8 anti-bot trial for Collie (shipped binary or linked in-memory engine).
pub(super) fn execute_collie_w8_trial(
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
    ablation_row: CollieRow,
    teardown: &mut Option<MicroError>,
) -> Result<AdapterTrialOutput, MicroError> {
    let started = Instant::now();
    let label = "compare/collie/w8-antibot";
    let browsers_root = super::resolve_verified_first_party_browsers_path(spec, label)?;
    let prepared = prepare_first_party_w8_plan("collie", spec, pg_addr, ablation_row)?;
    let home_dir = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Collie W8 trial".to_owned(),
        source,
    })?;
    let run_id = format!("{W8_RUN_ID_PREFIX}-collie");

    let (items, first_ms, last_ms, browser_launched) =
        if let Some(shipped_bin) = super::spec_shipped_bin(spec, label)? {
            let (items, first_ms, last_ms) = super::run_attached_engine(
                &shipped_bin,
                home_dir.path(),
                Some(&browsers_root),
                label,
                super::shutdown::Budget::new(started, spec.timeout_ms),
                teardown,
                |stdout, stdin| {
                    drive_w8_fresh_connection(
                        stdout, stdin, "collie", &run_id, &prepared, started, label,
                    )
                },
            )?;
            let launched = !items.is_empty();
            (items, first_ms, last_ms, launched)
        } else {
            let (engine, work, vfs) = super::build_linked_collie_engine(label)?;
            let deps = super::build_linked_engine_deps(
                home_dir.path(),
                Some(&browsers_root),
                &vfs,
                &work,
                4675,
            );
            let (items, first_ms, last_ms) = super::run_host_sized_in_memory_engine(
                engine,
                deps,
                label,
                "dialing linked Collie engine for W8 failed",
                super::shutdown::Budget::new(started, spec.timeout_ms),
                |reader, writer| {
                    drive_w8_fresh_connection(
                        reader, writer, "collie", &run_id, &prepared, started, label,
                    )
                },
            )
            .and_then(|reply| reply.record(teardown))?;
            let launched = super::linked_browser_launched(&work, 0);
            (items, first_ms, last_ms, launched)
        };

    Ok(finalize_w8_trial_output(
        "Collie",
        spec,
        items,
        browser_launched,
        first_ms,
        last_ms,
        started,
    ))
}

/// Executes a cold W8 anti-bot trial for Foxhound (shipped binary or linked in-memory engine).
pub(super) fn execute_foxhound_w8_cold(
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
    started: Instant,
    teardown: &mut Option<MicroError>,
) -> Result<AdapterTrialOutput, super::FoxhoundTrialError> {
    let label = "compare/foxhound/w8-antibot";
    let browsers_root = super::resolve_verified_first_party_browsers_path(spec, label)?;
    let ablation_row = match spec.guarantee_axis {
        GuaranteeAxis::Matched => CollieRow::Row0,
        GuaranteeAxis::Default => CollieRow::Default,
    };
    let prepared = prepare_first_party_w8_plan("foxhound", spec, pg_addr, ablation_row)?;
    let home_dir = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Foxhound W8 trial".to_owned(),
        source,
    })?;
    let run_id = format!("{W8_RUN_ID_PREFIX}-foxhound-cold");
    let transport = super::EngineTransportMode::from_spec(spec);
    let shipped_bin = super::spec_shipped_bin(spec, label)?;

    let (items, first_ms, last_ms, browser_launched) = match (shipped_bin.as_deref(), transport) {
        (Some(bin), _) => {
            let (items, first_ms, last_ms) = super::run_attached_engine(
                bin,
                home_dir.path(),
                Some(&browsers_root),
                label,
                super::shutdown::Budget::new(started, spec.timeout_ms),
                teardown,
                |stdout, stdin| {
                    drive_w8_fresh_connection(
                        stdout, stdin, "foxhound", &run_id, &prepared, started, label,
                    )
                },
            )?;
            let launched = !items.is_empty();
            (items, first_ms, last_ms, launched)
        }
        (None, super::EngineTransportMode::Attached) => {
            let bin = super::resolve_foxhound_engine_bin(None, label)?;
            let (items, first_ms, last_ms) = super::run_attached_engine(
                &bin,
                home_dir.path(),
                Some(&browsers_root),
                label,
                super::shutdown::Budget::new(started, spec.timeout_ms),
                teardown,
                |stdout, stdin| {
                    drive_w8_fresh_connection(
                        stdout, stdin, "foxhound", &run_id, &prepared, started, label,
                    )
                },
            )?;
            let launched = !items.is_empty();
            (items, first_ms, last_ms, launched)
        }
        (None, super::EngineTransportMode::Linked) => {
            let identity = Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("0.0.0")
                    .expect("invariant: literal version"),
                channel: Channel::CratesIo,
            };
            let composition = goodfetch_foxhound::composition();
            let metrics = Metrics::default();
            let work = metrics.counted_work().clone();
            let vfs = CountingVfs::register();
            let engine = Engine::new(identity, &composition)
                .map(|e| e.with_metrics(metrics))
                .map_err(|err| MicroError::WorkerFailed {
                    brick: label.to_owned(),
                    detail: format!("Foxhound Engine::new failed: {err}"),
                })?;
            let deps = super::build_linked_engine_deps(
                home_dir.path(),
                Some(&browsers_root),
                &vfs,
                &work,
                4675,
            );
            let (items, first_ms, last_ms) = super::run_host_sized_in_memory_engine(
                engine,
                deps,
                label,
                "dialing linked Foxhound engine for W8 failed",
                super::shutdown::Budget::new(started, spec.timeout_ms),
                |reader, writer| {
                    drive_w8_fresh_connection(
                        reader, writer, "foxhound", &run_id, &prepared, started, label,
                    )
                },
            )
            .and_then(|reply| reply.record(teardown))?;
            let launched = super::linked_browser_launched(&work, 0);
            (items, first_ms, last_ms, launched)
        }
    };

    Ok(finalize_w8_trial_output(
        "Foxhound",
        spec,
        items,
        browser_launched,
        first_ms,
        last_ms,
        started,
    ))
}

pub(super) fn finalize_w8_trial_output(
    product_label: &str,
    spec: &AdapterTrialSpec,
    items: Vec<AdapterItem>,
    browser_launched: bool,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
    started: Instant,
) -> AdapterTrialOutput {
    let pages_fetched = items.len() as u64;
    let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let ok = pages_fetched >= spec.expected_pages;
    AdapterTrialOutput {
        ok,
        error: (!ok).then(|| {
            format!(
                "{product_label} completed {pages_fetched}/{} W8 tasks",
                spec.expected_pages
            )
        }),
        pages_fetched,
        items,
        browser_launched,
        elapsed_ms: close_completed_ms,
        collie_actions: None,
        delivery_timing: Some(DeliveryTiming::from_milestones(
            first_result_ms,
            last_consumed_ms,
            close_completed_ms,
            pages_fetched,
        )),
        handler_calls: None,
        handled_mode: None,
        rendered_lifetime: None,
        teardown_error: None,
        container_pod: None,
        http_client: None,
    }
}

async fn drive_w8_fresh_connection<R, W>(
    reader: R,
    mut writer: W,
    needs: &str,
    run_id: &str,
    prepared: &PreparedW8Plan,
    started: Instant,
    label: &str,
) -> Result<(Vec<AdapterItem>, Option<f64>, Option<f64>), MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = tokio::io::AsyncBufReadExt::lines(BufReader::new(reader));
    let mut next_id = 1_u64;

    let hello = rpc_call(
        &mut lines,
        &mut writer,
        next_id,
        "hello",
        &json!({
            "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "needs": needs,
            "product_version": "0.0.0",
        }),
        label,
    )
    .await?;
    next_id += 1;
    check_rpc_ok(&hello, "hello", label)?;

    let out = drive_w8_on_session(
        &mut lines,
        &mut writer,
        &mut next_id,
        run_id,
        prepared,
        started,
        label,
    )
    .await?;
    let _ = writer.shutdown().await;
    Ok(out)
}

pub(super) type W8RunItemsTiming = (Vec<AdapterItem>, Option<f64>, Option<f64>);

/// Drives one W8 run (`run.start` -> `run.new_page` -> task visits -> `run.finish`)
/// on an already-greeted Collie or Foxhound JSON-RPC session.
pub(super) async fn drive_w8_on_session<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    run_id: &str,
    prepared: &PreparedW8Plan,
    started: Instant,
    label: &str,
) -> Result<W8RunItemsTiming, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let run_started = rpc_call(
        lines,
        writer,
        *next_id,
        "run.start",
        &json!({ "run_id": run_id, "settings": prepared.settings }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&run_started, "run.start", label)?;

    let run_result: Result<W8RunItemsTiming, MicroError> = async {
        let opened = rpc_call(
            lines,
            writer,
            *next_id,
            "run.new_page",
            &json!({ "run_id": run_id, "settings": {} }),
            label,
        )
        .await?;
        *next_id += 1;
        check_rpc_ok(&opened, "run.new_page", label)?;
        let page_id = opened["result"]["page_id"]
            .as_str()
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("run.new_page returned no page_id: {opened}"),
            })?
            .to_owned();

        let mut effective_dims = prepared.dims.clone();
        let mut observed_ua: Option<String> = None;
        let mut items = Vec::with_capacity(prepared.plan.len());
        let mut first_result_ms: Option<f64> = None;
        let mut last_consumed_ms: Option<f64> = None;

        for task in &prepared.plan {
            let url = prepared
                .task_url_overrides
                .get(&task.task_id)
                .cloned()
                .unwrap_or_else(|| format!("http://{}:{}{}", task.host, prepared.port, task.path));
            let item = visit_w8_task_page(
                lines,
                writer,
                next_id,
                &page_id,
                task,
                &url,
                prepared.timeout_ms,
                &mut effective_dims,
                &mut observed_ua,
                label,
            )
            .await?;
            let now_ms = started.elapsed().as_secs_f64() * 1000.0;
            if first_result_ms.is_none() {
                first_result_ms = Some(now_ms);
            }
            last_consumed_ms = Some(now_ms);
            items.push(item);
        }

        // Backfill the final observed Access dimensions (engine, browser_major, build_age)
        // onto every item so item 0 carries the exact observed User-Agent major.
        if let Ok(dims_json) = serde_json::to_value(&effective_dims) {
            for item in &mut items {
                if let Some(fields) = item.fields.as_mut() {
                    fields.insert("access_dimensions".to_owned(), dims_json.clone());
                    if let Some(ua) = &observed_ua {
                        fields
                            .entry("user_agent".to_owned())
                            .or_insert_with(|| json!(ua));
                    }
                }
            }
        }

        Ok((items, first_result_ms, last_consumed_ms))
    }
    .await;

    // Always invoke `run.finish` once `run.start` succeeded so the engine tears down
    // spawned Chromium grandchildren cleanly even when a task RPC fails.
    let finish_reply = rpc_call(
        lines,
        writer,
        *next_id,
        "run.finish",
        &json!({ "run_id": run_id }),
        label,
    )
    .await;
    *next_id += 1;

    // A task error cannot mask a broken transport during cleanup.
    let finished = finish_reply?;
    let outcome = run_result?;
    check_rpc_ok(&finished, "run.finish", label)?;
    Ok(outcome)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single W8 task visit threads JSON-RPC handles, page id, task plan, URL, timeout, mutable effective dimensions, observed UA, and diagnostic label"
)]
async fn visit_w8_task_page<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    page_id: &str,
    task: &W8TaskPlan,
    url: &str,
    timeout_ms: u64,
    effective_dims: &mut W8AccessDimensions,
    observed_ua: &mut Option<String>,
    label: &str,
) -> Result<AdapterItem, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let status =
        navigate_and_settle_w8_page(lines, writer, next_id, page_id, url, timeout_ms, label)
            .await?;

    let formats_reply = rpc_call(
        lines,
        writer,
        *next_id,
        "page.formats",
        &json!({
            "page_id": page_id,
            "formats": {
                "html": { "kind": "raw" },
                "metadata": true,
            },
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&formats_reply, "page.formats", label)?;

    let final_url = formats_reply["result"]["url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .unwrap_or(url)
        .to_owned();
    let title = formats_reply["result"]["metadata"]["title"]
        .as_str()
        .map(str::to_owned);
    let raw_html = formats_reply["result"]["html"].as_str().unwrap_or_default();
    let bytes = raw_html.len() as u64;

    let records = if task.task_id == "access/4" || task.path == "/version" {
        evaluate_w8_version_records(
            lines,
            writer,
            next_id,
            page_id,
            raw_html,
            effective_dims,
            observed_ua,
            label,
        )
        .await?
    } else {
        parse_w8_html_records(raw_html)
    };

    let mut fields = BTreeMap::new();
    fields.insert("task_id".to_owned(), json!(task.task_id));
    fields.insert("records".to_owned(), Value::Array(records));
    if let Ok(dims_json) = serde_json::to_value(&*effective_dims) {
        fields.insert("access_dimensions".to_owned(), dims_json);
    }
    if let Some(ua) = observed_ua.as_deref() {
        fields.insert("user_agent".to_owned(), json!(ua));
    }

    Ok(AdapterItem {
        url: final_url,
        status,
        title,
        main_text: None,
        format: Some("html".to_owned()),
        fields: Some(fields),
        script_marker: None,
        rendered_page: None,
        bytes,
    })
}

async fn navigate_and_settle_w8_page<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    page_id: &str,
    url: &str,
    timeout_ms: u64,
    label: &str,
) -> Result<u16, MicroError>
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
            "timeout": timeout_ms.max(1),
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&navigated, "page.goto", label)?;

    let settled = rpc_call(
        lines,
        writer,
        *next_id,
        "page.wait_for_load_state",
        &json!({
            "page_id": page_id,
            "state": "networkidle",
            "timeout": 8_000,
        }),
        label,
    )
    .await?;
    *next_id += 1;
    // Detector pages such as CreepJS may leave background iframe/worker probes
    // open past `networkidle` even after posting their `/reports` payload;
    // tolerate `deadline_exceeded` on the settle wait while still failing closed
    // on any other protocol error.
    let is_settle_timeout =
        settled.pointer("/error/data/code").and_then(Value::as_str) == Some("deadline_exceeded");
    if !is_settle_timeout {
        check_rpc_ok(&settled, "page.wait_for_load_state", label)?;
    }

    Ok(navigated["result"]["response"]["status"]
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
        .unwrap_or(200))
}

#[expect(
    clippy::too_many_arguments,
    reason = "version-page UA backfill threads JSON-RPC handles, page id, HTML body, mutable dimensions, observed UA, and label"
)]
async fn evaluate_w8_version_records<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    page_id: &str,
    raw_html: &str,
    effective_dims: &mut W8AccessDimensions,
    observed_ua: &mut Option<String>,
    label: &str,
) -> Result<Vec<Value>, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Only evaluate `navigator.userAgent` on the static `/version` page (never on
    // `/probe` or `/cdp-probe`) so we report the exact claimed major version
    // graded by Proving ground without touching CDP state on detector pages.
    let ua_reply = rpc_call(
        lines,
        writer,
        *next_id,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "() => navigator.userAgent",
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&ua_reply, "page.evaluate", label)?;
    if let Some(ua) = ua_reply
        .pointer("/result/value")
        .or_else(|| ua_reply.get("result"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        *observed_ua = Some(ua.to_owned());
        if let Some((engine, major)) = claimed_browser_from_version_string(ua) {
            effective_dims.engine = engine;
            effective_dims.browser_major = major;
            effective_dims.build_age = grade_build_age(engine, major);
        }
    }
    let as_of = parse_version_as_of_date(raw_html).unwrap_or(W8_BUILD_AGE_AS_OF);
    let graded = grade_build_age_on(effective_dims.engine, as_of, effective_dims.browser_major);
    effective_dims.build_age = graded.clone();
    Ok(vec![json!({
        "id": "version-check",
        "major": effective_dims.browser_major.to_string(),
        "level": graded.level.map_or("current", BuildAgeLevel::label),
    })])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antibot_w8::{BrowserEngine, rung1_core_browser_tasks};
    use crate::competitor::CompileAxis;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::task::JoinSet;

    fn sample_w8_spec(guarantee_axis: GuaranteeAxis) -> AdapterTrialSpec {
        AdapterTrialSpec {
            scenario: crate::antibot_w8::W8_SCENARIO_NAME.to_owned(),
            seed_url: "http://2.access.test:18080/probe".to_owned(),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: 3,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis,
            profile_name: format!("base-{}", guarantee_axis.label()),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 30_000,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_proving_ground_access_records_and_version_date_from_raw_html() {
        let html = r#"<!doctype html>
<html><body><main>
<article class="record" data-id="probe">
<p>Code: <span class="code">deadbeef</span></p>
</article>
<article class="record" data-id="cdp-probe">
<p>Code: <span class="code">01234567</span></p>
</article>
</main></body></html>"#;
        let records = parse_w8_html_records(html);
        assert_eq!(
            records,
            vec![
                json!({ "id": "probe", "code": "deadbeef" }),
                json!({ "id": "cdp-probe", "code": "01234567" }),
            ]
        );

        let version_html = r#"<p>as of <time datetime="2026-12-08">2026-12-08</time>.</p>"#;
        assert_eq!(parse_version_as_of_date(version_html), Some("2026-12-08"));
    }

    #[test]
    fn builds_valid_engine_settings_for_each_w8_access_mode_and_fingerprint_method() {
        let host_ips = BTreeMap::from([("2.access.test".to_owned(), "127.0.0.1".to_owned())]);
        let spec = sample_w8_spec(GuaranteeAxis::Default);

        // Stealth + Engine omits `stealth.fingerprint_method` to avoid EngineUnavailable.
        let engine_dims = W8AccessDimensions::new(
            FingerprintMethod::Engine,
            BrowserEngine::Chromium,
            AccessMode::Stealth,
            159,
            None,
        );
        let engine_settings =
            build_w8_settings_json(CollieRow::Default, &host_ips, &engine_dims, &spec)
                .expect("stealth engine settings");
        assert_eq!(
            engine_settings.pointer("/browser/access_mode"),
            Some(&json!("stealth"))
        );
        assert!(
            engine_settings.get("stealth").is_none(),
            "Engine method must omit stealth.fingerprint_method so engine auto-falls back to basic"
        );

        // Stealth + JsInjection uses underscore `js_injection`.
        let js_dims = W8AccessDimensions::new(
            FingerprintMethod::JsInjection,
            BrowserEngine::Chromium,
            AccessMode::Stealth,
            159,
            None,
        );
        let js_settings = build_w8_settings_json(CollieRow::Default, &host_ips, &js_dims, &spec)
            .expect("stealth js settings");
        assert_eq!(
            js_settings.pointer("/stealth/fingerprint_method"),
            Some(&json!("js_injection"))
        );

        // Standard omits `stealth` completely (never places masking beside standard).
        let std_dims = W8AccessDimensions::new(
            FingerprintMethod::None,
            BrowserEngine::Chromium,
            AccessMode::Standard,
            159,
            None,
        );
        let std_settings = build_w8_settings_json(CollieRow::Row0, &host_ips, &std_dims, &spec)
            .expect("standard settings");
        assert_eq!(
            std_settings.pointer("/browser/access_mode"),
            Some(&json!("standard"))
        );
        assert!(std_settings.get("stealth").is_none());
    }

    async fn serve_w8_mock_rpc<R, W>(srv_r: R, mut srv_w: W) -> Vec<String>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(srv_r).lines();
        let mut seen_methods = Vec::new();
        let mut last_url = String::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
            let id = msg["id"].clone();
            let method = msg["method"].as_str().expect("method").to_owned();
            seen_methods.push(method.clone());
            let result = match method.as_str() {
                "run.new_page" => json!({ "page_id": "p-w8" }),
                "page.goto" => {
                    assert_eq!(msg["params"]["wait_until"], json!("load"));
                    last_url = msg["params"]["url"].as_str().unwrap_or_default().to_owned();
                    json!({ "response": { "status": 200 } })
                }
                "page.wait_for_load_state" => {
                    assert_eq!(msg["params"]["state"], json!("networkidle"));
                    json!({})
                }
                "page.formats" => {
                    let html = if last_url.ends_with("/probe") {
                        r#"<article class="record" data-id="probe"><p>Code: <span class="code">aa11bb22</span></p></article>"#
                    } else if last_url.ends_with("/cdp-probe") {
                        r#"<article class="record" data-id="cdp-probe"><p>Code: <span class="code">cc33dd44</span></p></article>"#
                    } else {
                        r#"<p>as of <time datetime="2026-12-08">2026-12-08</time>.</p>"#
                    };
                    json!({
                        "url": last_url,
                        "html": html,
                        "metadata": { "title": "w8" },
                    })
                }
                "page.evaluate" => {
                    json!({ "value": "Mozilla/5.0 Chrome/158.0.0.0 Safari/537.36" })
                }
                _ => json!({}),
            };
            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
            srv_w
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .expect("write");
            srv_w.flush().await.expect("flush");
        }
        seen_methods
    }

    #[test]
    fn drives_w8_session_with_networkidle_raw_html_and_version_user_agent_backfill() {
        let runtime = crate::bricks::build_runtime("w8-rpc-test", 2, 1).expect("runtime");
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(serve_w8_mock_rpc(srv_r, srv_w));

            let (cli_r, mut cli_w) = tokio::io::split(client_io);
            let mut lines = BufReader::new(cli_r).lines();
            let mut next_id = 1_u64;
            let prepared = PreparedW8Plan {
                plan: rung1_core_browser_tasks(),
                port: 18080,
                timeout_ms: 30_000,
                dims: W8AccessDimensions::new(
                    FingerprintMethod::Basic,
                    BrowserEngine::Chromium,
                    AccessMode::Stealth,
                    159,
                    None,
                ),
                settings: json!({}),
                task_url_overrides: BTreeMap::new(),
            };
            let (items, first_ms, last_ms) = drive_w8_on_session(
                &mut lines,
                &mut cli_w,
                &mut next_id,
                "w8-test",
                &prepared,
                Instant::now(),
                "test/w8-rpc",
            )
            .await
            .expect("drive_w8_on_session");
            let _ = cli_w.shutdown().await;
            let methods = srv_set
                .join_next()
                .await
                .expect("joined")
                .expect("server ok");

            assert!(first_ms.is_some() && last_ms.is_some());
            assert_eq!(items.len(), 3);
            assert_eq!(
                items[0].fields.as_ref().unwrap()["records"],
                json!([{ "id": "probe", "code": "aa11bb22" }])
            );
            assert_eq!(
                items[1].fields.as_ref().unwrap()["records"],
                json!([{ "id": "cdp-probe", "code": "cc33dd44" }])
            );
            assert_eq!(
                items[2].fields.as_ref().unwrap()["records"],
                json!([{ "id": "version-check", "major": "158", "level": "info" }])
            );
            // Backfilled observed Chrome 158 major onto item 0 as well.
            assert_eq!(
                items[0].fields.as_ref().unwrap()["access_dimensions"]["browser_major"],
                json!(158)
            );
            // `page.evaluate` ran ONLY once (for `/version`, never on `/probe` or `/cdp-probe`).
            assert_eq!(
                methods
                    .iter()
                    .filter(|m| m.as_str() == "page.evaluate")
                    .count(),
                1
            );
        });
    }

    #[test]
    fn identified_mode_without_signing_credentials_fails_closed_in_prepare_plan() {
        let mut spec = sample_w8_spec(GuaranteeAxis::Default);
        spec.extra
            .insert("w8_arm".to_owned(), json!("collie-identified"));
        let pg_addr: SocketAddr = "127.0.0.1:18080".parse().expect("addr");
        let err = prepare_first_party_w8_plan("collie", &spec, pg_addr, CollieRow::Default)
            .err()
            .expect("Identified mode without signing credentials must fail closed");
        assert!(
            err.to_string().contains("identified"),
            "error should mention identified mode, got: {err}"
        );

        // Providing both signing key and signature agent succeeds with `browser.access_mode = "identified"`.
        spec.extra
            .insert("identified_signing_key".to_owned(), json!("test-key-pem"));
        spec.extra.insert(
            "identified_signature_agent".to_owned(),
            json!("https://agent.example"),
        );
        let prepared = prepare_first_party_w8_plan("collie", &spec, pg_addr, CollieRow::Default)
            .expect("Identified mode with credentials must prepare cleanly");
        assert_eq!(
            prepared.settings.pointer("/browser/access_mode"),
            Some(&json!("identified"))
        );
    }

    #[tokio::test]
    async fn a_failed_page_cannot_hide_a_lost_session_during_finish() {
        let spec = sample_w8_spec(GuaranteeAxis::Default);
        let prepared = prepare_first_party_w8_plan(
            "foxhound",
            &spec,
            spec.proving_ground_addr.parse().expect("address"),
            CollieRow::Default,
        )
        .expect("prepare");
        let replies = br#"{"jsonrpc":"2.0","id":1,"result":{}}
{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"page refused"}}
"#;
        let mut lines = BufReader::new(&replies[..]).lines();
        let mut next_id = 1;

        let failure = drive_w8_on_session(
            &mut lines,
            &mut tokio::io::sink(),
            &mut next_id,
            "finish-eof",
            &prepared,
            Instant::now(),
            "test/finish-eof",
        )
        .await
        .expect_err("no finish reply");

        assert!(matches!(
            failure,
            MicroError::Io { source, .. } if source.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn drive_w8_on_session_calls_run_finish_on_rpc_error_checks_evaluate_and_passes_timeout() {
        let runtime = crate::bricks::build_runtime("w8-rpc-err-test", 2, 1).expect("runtime");

        // 1. Verify `page.goto` receives spec timeout AND `page.evaluate` error fails closed AND `run.finish` runs.
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(srv_r).lines();
                let mut seen_methods = Vec::new();
                let mut goto_timeouts = Vec::new();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().expect("method").to_owned();
                    seen_methods.push(method.clone());
                    let reply = match method.as_str() {
                        "run.new_page" => {
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "page_id": "p-err" } })
                        }
                        "page.goto" => {
                            goto_timeouts.push(msg["params"].get("timeout").cloned());
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "response": { "status": 200 } } })
                        }
                        "page.formats" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "url": "http://4.access.test:18080/version",
                                "html": r#"<p>as of <time datetime="2026-12-08">2026-12-08</time>.</p>"#,
                                "metadata": { "title": "v" }
                            }
                        }),
                        "page.evaluate" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32000, "message": "eval_failed" }
                        }),
                        _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    };
                    srv_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write");
                    srv_w.flush().await.expect("flush");
                }
                (seen_methods, goto_timeouts)
            });

            let (cli_r, mut cli_w) = tokio::io::split(client_io);
            let mut lines = BufReader::new(cli_r).lines();
            let mut next_id = 1_u64;
            let mut spec = sample_w8_spec(GuaranteeAxis::Default);
            spec.timeout_ms = 12_345;
            spec.extra.insert(
                crate::witness::antibot_w8::W8_PLAN_SPEC_KEY.to_owned(),
                serde_json::to_value(&rung1_core_browser_tasks()[2..3]).expect("plan"),
            );
            let pg_addr: SocketAddr = "127.0.0.1:18080".parse().expect("addr");
            let prepared =
                prepare_first_party_w8_plan("collie", &spec, pg_addr, CollieRow::Default)
                    .expect("prepare");
            let res = drive_w8_on_session(
                &mut lines,
                &mut cli_w,
                &mut next_id,
                "w8-err-test",
                &prepared,
                Instant::now(),
                "test/w8-rpc-err",
            )
            .await;
            let _ = cli_w.shutdown().await;
            let (methods, goto_timeouts) = srv_set
                .join_next()
                .await
                .expect("joined")
                .expect("server ok");

            assert!(
                res.is_err(),
                "page.evaluate RPC error must fail closed instead of fabricating major 159"
            );
            assert_eq!(
                goto_timeouts,
                vec![Some(json!(12_345))],
                "page.goto must pass spec.timeout_ms"
            );
            assert!(
                methods.iter().any(|m| m == "run.finish"),
                "drive_w8_on_session MUST send run.finish on task RPC error, got {methods:?}"
            );
        });
    }
}
