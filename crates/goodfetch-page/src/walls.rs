//! The Wall allowance (ADR 0052; spec #577, ticket #757): reading past Walls
//! (`paywall`, `consent_wall`, `ad_blocker_wall`) only on domains a person
//! approved in `wall.domains`, refetching without the site's stored data only
//! on domains also in `wall.refetch_domains`, with `wall.denied_domains`
//! always winning (even over `*`).
//!
//! All detection is generic and rule-data driven (`goodfetch_clean_up_rules::walls`):
//! - compiled once per Run on [`RunWalls`], zero per-page recompilation;
//! - executed inside `recovery`'s single composed detection read (`page_check.js`);
//! - records Provenance actions + `wall` marker and at most one Audit log
//!   entry (`wall_allowance_used`) per `(run, domain)`;
//! - a refetch stopped by 401/403, a Block cause, or a login page ends
//!   refetching for that registrable domain for the rest of the Run and calls
//!   `RunIndex::record_refetch_stop` so `needs-you list` shows
//!   `wall_refetch_stopped`.
mod refetch_block;

use std::time::Duration;

use goodfetch_clean_up_rules::walls::withholds_content;
use goodfetch_engine::CallError;
use goodfetch_engine::audit::Origin;
use goodfetch_engine::needs_you::consent::ConsentDomains;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::needs_you::WALL_ALLOWANCE_USED;
use goodfetch_protocol::page::{PageId, PageResponse, SessionId};
use goodfetch_protocol::settings::{
    SETTING_LOCKED, SettingLimit, SettingLockedDetails, SettingsLayer, WALL_DENIED_DOMAINS,
    WALL_DOMAINS, WALL_ON_WALL, WALL_REFETCH_DOMAINS,
};
use goodfetch_protocol::wall::{WallKind, WallMarker};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::blocks::BlockClassifier;
use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::cdp::driver::{ArrivedDocument, PageDriver};
use crate::interception::{ConsentHandling, WallRefetchGuard, domain_key};
use crate::page_owner::PageOwner;
use crate::page_reads::Reads;
use crate::trace;
pub(crate) use crate::wall_state::{RefetchEligibility, WallAsk};

/// Upper bound on waiting for child-frame/OOPIF Consent prompt runner first
/// passes during a Wall refetch (capped by `action_deadline`; #1071).
const REFETCH_CHILD_CONSENT_WAIT: Duration = Duration::from_secs(4);

/// Isolated-world snippet that snapshots the first-served document HTML (after
/// any Wall overlay hiding) so a refused Wall refetch can restore what was
/// first served (ADR 0052; #1071).
const SNAPSHOT_SERVED_HTML: &str = r"() => {
  const dt = document.doctype
    ? new XMLSerializer().serializeToString(document.doctype) + '\n'
    : '';
  return document.documentElement ? dt + document.documentElement.outerHTML : '';
}";

/// Isolated-world snippet that reads the Consent prompt runner's first-pass
/// state on a reloaded Wall refetch document (ADR 0052; #1071).
const CONSENT_DETECTING_READ: &str =
    "() => globalThis[Symbol.for('goodfetch.consent')]?.detecting() ?? 'none'";

/// Isolated-world snippet that hides a matched covering overlay and lifts any
/// `overflow: hidden` scroll lock the Wall left (ADR 0052).
pub(crate) const UNLOCK_WALL: &str = r"(selector) => {
  if (selector) {
    for (const el of document.querySelectorAll(selector)) {
      el.style.setProperty('display', 'none', 'important');
    }
  }
  if (document.documentElement) {
    document.documentElement.style.removeProperty('overflow');
    document.documentElement.style.removeProperty('position');
  }
  if (document.body) {
    document.body.style.removeProperty('overflow');
    document.body.style.removeProperty('position');
  }
  return true;
}";

/// Effective `wall.on_wall` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnWall {
    Report,
    Ask,
}

/// Resolved Wall allowance policy for a Run.
#[derive(Clone, Debug)]
pub(crate) struct WallPolicy {
    allowed: ConsentDomains,
    refetch: ConsentDomains,
    denied: ConsentDomains,
    on_wall: OnWall,
}

impl WallPolicy {
    /// Resolves `wall.*` from `settings`.
    pub(crate) fn of(settings: &Resolved) -> Self {
        let allowed = ConsentDomains::of(settings.value(&WALL_DOMAINS));
        let refetch = ConsentDomains::of(settings.value(&WALL_REFETCH_DOMAINS));
        let denied = ConsentDomains::of(settings.value(&WALL_DENIED_DOMAINS));
        let on_wall = match settings.value(&WALL_ON_WALL).as_str() {
            Some("ask") => OnWall::Ask,
            _ => OnWall::Report,
        };
        Self {
            allowed,
            refetch,
            denied,
            on_wall,
        }
    }

    /// Whether `domain` is denied by `wall.denied_domains` (always wins, even
    /// over `*`).
    pub(crate) fn is_denied(&self, domain: &str) -> bool {
        self.denied.covers(domain)
    }

    /// Whether `domain` is allowed to read past Walls (`wall.domains` minus
    /// `wall.denied_domains`).
    pub(crate) fn is_allowed(&self, domain: &str) -> bool {
        !self.is_denied(domain) && self.allowed.covers(domain)
    }

    /// Whether `domain` is allowed to refetch without site data
    /// (`wall.refetch_domains`, only when also in `wall.domains` and not
    /// denied).
    pub(crate) fn is_refetch_allowed(&self, domain: &str) -> bool {
        self.is_allowed(domain) && self.refetch.covers(domain)
    }

    /// Effective `wall.on_wall` for `domain`: a denied domain always acts as
    /// `Report` (ADR 0052).
    pub(crate) fn on_wall_for(&self, domain: &str) -> OnWall {
        if self.is_denied(domain) {
            OnWall::Report
        } else {
            self.on_wall
        }
    }

    /// Whether any domain is allowed at all (fast path for ordinary runs).
    pub(crate) fn has_any_allowance(&self) -> bool {
        !self.allowed.is_empty()
    }

    /// Whether Wall detection must run on pages in this Run: whenever any
    /// domain is allowed OR `wall.on_wall` is `ask` (ADR 0052).
    pub(crate) fn needs_detection(&self) -> bool {
        self.has_any_allowance() || self.on_wall == OnWall::Ask
    }
}

/// Refusal when an interactive answer attempts to widen `wall.refetch_domains`,
/// which is only set in Operator policy or user/project configuration, never
/// by an answer (ADR 0052).
pub(crate) fn refuse_refetch_answer_widening(layer: SettingsLayer) -> CallError {
    CallError::new(
        &SETTING_LOCKED,
        "`wall.refetch_domains` can only be set in Operator policy or user/project configuration, never widened by an answer (ADR 0052).",
        &SettingLockedDetails {
            key: WALL_REFETCH_DOMAINS.name.to_owned(),
            layer,
            limit: SettingLimit {
                key: WALL_REFETCH_DOMAINS.name.to_owned(),
                value: Value::Array(Vec::new()),
                layer: SettingsLayer::OperatorPolicy,
                origin: None,
            },
            fix: "edit `wall.refetch_domains` in configuration instead of answering a pause"
                .to_owned(),
        },
    )
}

/// Wall detection output read inside `recovery`'s composed `page_check.js`.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct WallObservation {
    /// Detected Wall kind: `"paywall"` or `"ad_blocker_wall"`.
    pub(crate) kind: Option<String>,
    /// Matching overlay selector, when one covered the page.
    pub(crate) overlay_selector: Option<String>,
    /// Whether any JSON-LD `isAccessibleForFree: false` section had no text in
    /// the served HTML.
    #[serde(default)]
    pub(crate) paid_section_empty: bool,
    /// Word count of the served page's main content.
    #[serde(default)]
    pub(crate) main_words: usize,
}

impl WallObservation {
    pub(crate) fn wall_kind(&self) -> Option<WallKind> {
        match self.kind.as_deref() {
            Some("paywall") => Some(WallKind::Paywall),
            Some("ad_blocker_wall") => Some(WallKind::AdBlockerWall),
            Some("consent_wall") => Some(WallKind::ConsentWall),
            _ => None,
        }
    }
}

/// Page context needed to handle a detected Wall and, if eligible, run one
/// uncached refetch without site data (ADR 0052).
pub(crate) struct WallContext<'a> {
    pub(crate) run: &'a BrowserRun,
    pub(crate) session: &'a SessionId,
    pub(crate) page_id: &'a PageId,
    pub(crate) driver: &'a PageDriver,
    pub(crate) owner: &'a PageOwner,
    pub(crate) blocks: &'a dyn BlockClassifier,
}

/// Applies the Wall allowance after `recovery`'s composed read detects a Wall.
pub(crate) async fn handle_detected_wall<F, Fut>(
    ctx: &WallContext<'_>,
    response: &PageResponse,
    observation: &WallObservation,
    eligibility: RefetchEligibility,
    is_login_page: F,
) where
    F: FnOnce(PageResponse) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let Some(kind) = observation.wall_kind() else {
        return;
    };
    let Some(domain) = domain_key(&response.url) else {
        return;
    };
    let Some(settings) = ctx
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved)
    else {
        return;
    };
    let policy = WallPolicy::of(settings);
    if !policy.is_allowed(&domain) {
        let mode = policy.on_wall_for(&domain);
        trace::provenance_with(&ctx.run.trace, || {
            json!({
                "action": "left",
                "page_id": ctx.page_id,
                "session_id": ctx.session,
                "url": response.url,
                "domain": domain,
                "wall": WallMarker { kind, vendor: None },
                "on_wall": match mode {
                    OnWall::Report => "report",
                    OnWall::Ask => "ask",
                },
            })
        })
        .await;
        if mode == OnWall::Ask {
            ctx.owner.put_wall_ask(WallAsk {
                domain,
                kind,
                url: response.url.clone(),
            });
        }
        return;
    }

    ctx.owner.tag_pending_cache_wall(&domain);
    let mut actions = vec!["read_served"];
    if let Some(selector) = observation.overlay_selector.as_deref() {
        let _ = Reads::of(CdpPage::of(ctx.driver))
            .in_page(UNLOCK_WALL, json!(selector), "wall.hide")
            .await;
        actions.push("hidden");
    }

    let marker = WallMarker { kind, vendor: None };
    trace::provenance_with(&ctx.run.trace, || {
        json!({
            "action": "wall_allowance",
            "page_id": ctx.page_id,
            "session_id": ctx.session,
            "url": response.url,
            "domain": domain,
            "wall": marker,
            "actions": actions,
        })
    })
    .await;

    record_wall_audit(ctx, settings, &domain, kind, &actions).await;

    if kind != WallKind::Paywall
        || !withholds_content(true, observation.paid_section_empty, observation.main_words)
        || !policy.is_refetch_allowed(&domain)
    {
        return;
    }
    Box::pin(attempt_refetch(
        ctx,
        response,
        &domain,
        kind,
        eligibility,
        is_login_page,
    ))
    .await;
}

async fn record_wall_audit(
    ctx: &WallContext<'_>,
    settings: &Resolved,
    domain: &str,
    kind: WallKind,
    actions: &[&str],
) {
    if !ctx.run.walls.mark_audited(domain) {
        return;
    }
    let layer = settings
        .effective(&WALL_DOMAINS)
        .map(|effective| effective.layer);
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer,
        run_id: Some(ctx.run.identity.id().clone()),
    };
    let _ = ctx
        .run
        .engine
        .audit()
        .record(
            &origin,
            &WALL_ALLOWANCE_USED,
            json!({
                "domain": domain,
                "kind": kind,
                "actions": actions,
            }),
            ctx.run.identity.clock().timestamp(),
        )
        .await;
}

/// First-served document identity for a Wall refetch attempt.
struct RefetchTarget<'a> {
    response: &'a PageResponse,
    domain: &'a str,
    kind: WallKind,
}

async fn attempt_refetch<F, Fut>(
    ctx: &WallContext<'_>,
    response: &PageResponse,
    domain: &str,
    kind: WallKind,
    eligibility: RefetchEligibility,
    is_login_page: F,
) where
    F: FnOnce(PageResponse) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if let Err(reason) =
        ctx.run
            .walls
            .try_begin_refetch(&response.url, domain, ctx.session, eligibility)
    {
        trace::provenance_with(&ctx.run.trace, || {
            json!({
                "action": "refetch_skipped",
                "page_id": ctx.page_id,
                "session_id": ctx.session,
                "url": response.url,
                "domain": domain,
                "reason": reason.as_str(),
            })
        })
        .await;
        return;
    }

    let first_served = snapshot_first_served_document(ctx, response).await;
    let origin = Url::parse(&response.url)
        .map(|parsed| parsed.origin().ascii_serialization())
        .unwrap_or_default();
    // Starts in `SuppressingReloads` (S1) so pre-clear timers cannot steal
    // the single refetch slot while Fetch arms and site data clears.
    let refetch_guard = ctx.owner.begin_wall_refetch(domain);
    // Arm CDP `Fetch` before reloading so clean relayed Sessions with Filter
    // lists off never reload unguarded; fail closed if Fetch cannot arm.
    if ctx.owner.ensure_fetch().await.is_err() {
        refuse_and_restore(
            ctx,
            &refetch_guard,
            RefetchRefusal {
                first_response: response,
                reloaded_url: None,
                reloaded_loader: None,
                first_served: None,
                domain,
                cause: "refetch_failed",
            },
        )
        .await;
        return;
    }
    // S2: if the first-served page mutated its live URL (e.g. `replaceState`),
    // navigate back to `response.url` instead of reloading the mutated URL
    // (keeping fresh/replay `about:blank` pages on `Page.reload`).
    let use_reload = match ctx.owner.current_url() {
        Some(ref current) if current != "about:blank" => current == &response.url,
        _ => true,
    };
    let refetch_outcome = CdpPage::of(ctx.driver)
        .clear_site_data_and_reload_uncached(&origin, &response.url, use_reload, || {
            refetch_guard.begin_refetching();
        })
        .await;

    match refetch_outcome {
        Ok(Some(reloaded)) => {
            finish_refetch_document(
                ctx,
                &refetch_guard,
                RefetchTarget {
                    response,
                    domain,
                    kind,
                },
                reloaded,
                first_served,
                is_login_page,
            )
            .await;
        }
        Ok(None) => {
            record_refetched_provenance(ctx, &response.url, domain, kind).await;
        }
        Err(_) => {
            refuse_and_restore(
                ctx,
                &refetch_guard,
                RefetchRefusal {
                    first_response: response,
                    reloaded_url: None,
                    reloaded_loader: None,
                    first_served,
                    domain,
                    cause: "refetch_failed",
                },
            )
            .await;
        }
    }
}

async fn finish_refetch_document<F, Fut>(
    ctx: &WallContext<'_>,
    refetch_guard: &WallRefetchGuard,
    target: RefetchTarget<'_>,
    reloaded: ArrivedDocument,
    first_served: Option<FirstServedDocument>,
    is_login_page: F,
) where
    F: FnOnce(PageResponse) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let RefetchTarget {
        response,
        domain,
        kind,
    } = target;
    let base_loader = base_request_id(&reloaded.response.request_id).to_owned();
    let reloaded_loader = reloaded
        .loader
        .clone()
        .unwrap_or_else(|| base_loader.clone());
    // Mark BOTH `reloaded.response.request_id` and `reloaded.loader`
    // judged at once so neither the refetch document nor any non-Fetch
    // replacement fires `judge_unjudged` or the Challenge ladder on
    // the next page call (ADR 0052; #1071).
    ctx.owner
        .mark_document_judged(&reloaded.response.request_id);
    if let Some(loader) = reloaded.loader.as_deref() {
        ctx.owner.mark_document_judged(loader);
    }
    let clock = ctx.run.identity.clock();
    ctx.owner
        .record_navigation_observation_for_request(&clock, &reloaded.response.request_id);
    if let Some(cause) = classify_refetch_refusal(
        ctx,
        refetch_guard,
        &reloaded,
        &reloaded_loader,
        is_login_page,
    )
    .await
    {
        refuse_and_restore(
            ctx,
            refetch_guard,
            RefetchRefusal {
                first_response: response,
                reloaded_url: Some(&reloaded.response.url),
                reloaded_loader: Some(&reloaded_loader),
                first_served,
                domain,
                cause: &cause,
            },
        )
        .await;
        return;
    }
    record_refetched_provenance(ctx, &response.url, domain, kind).await;
}

/// Checks whether a reloaded Wall refetch document was refused by a Block
/// cause, HTTP 401/403, a login page, or a withholding Consent wall, returning
/// the stop cause name when refused (ADR 0052; #1071).
async fn classify_refetch_refusal<F, Fut>(
    ctx: &WallContext<'_>,
    refetch_guard: &WallRefetchGuard,
    reloaded: &ArrivedDocument,
    reloaded_loader: &str,
    is_login_page: F,
) -> Option<String>
where
    F: FnOnce(PageResponse) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // S5: keep `SuppressingReloads` active across Block/401/403/login AND
    // Consent waiting so delayed `<meta refresh>` / `setTimeout(location.reload)`
    // cannot escape during consent verdict checks. Child frames, OOPIFs, and
    // subresources have `main_document == false` and are never suppressed.
    refetch_guard.suppress_reloads();
    if let Some(block) = refetch_block::classify_reloaded_block(ctx, refetch_guard, reloaded).await
    {
        return Some(block.cause.as_str().to_owned());
    }
    if reloaded.response.status == 401 || reloaded.response.status == 403 {
        return Some(format!("http_{}", reloaded.response.status));
    }
    let base_loader = base_request_id(&reloaded.response.request_id);
    if let Some((current_loader, current_response, _)) = ctx.owner.current_document()
        && current_loader != base_loader
        && (current_response.status == 401 || current_response.status == 403)
    {
        return Some(format!("http_{}", current_response.status));
    }
    if is_login_page(reloaded.response.clone()).await {
        return Some("login_page".to_owned());
    }
    if reloaded_withholding_consent_wall(ctx, reloaded_loader).await {
        return Some("consent_required".to_owned());
    }
    None
}

/// Snapshot of the first-served document captured before a Wall refetch so
/// a refused refetch can restore what was first served (ADR 0052; #1071).
struct FirstServedDocument {
    url: String,
    status: u16,
    content_type: String,
    html: String,
}

/// Metadata describing a refused Wall refetch for [`refuse_and_restore`].
struct RefetchRefusal<'a> {
    first_response: &'a PageResponse,
    reloaded_url: Option<&'a str>,
    reloaded_loader: Option<&'a str>,
    first_served: Option<FirstServedDocument>,
    domain: &'a str,
    cause: &'a str,
}

pub(super) fn base_request_id(request_id: &str) -> &str {
    request_id
        .split_once('#')
        .map_or(request_id, |(base, _)| base)
}

async fn snapshot_first_served_document(
    ctx: &WallContext<'_>,
    response: &PageResponse,
) -> Option<FirstServedDocument> {
    let dom_html = Reads::of(CdpPage::of(ctx.driver))
        .in_page_if_readable::<_, String>(
            SNAPSHOT_SERVED_HTML,
            &Value::Null,
            "wall.snapshot_served",
        )
        .await
        .ok()
        .flatten()
        .filter(|html| !html.is_empty());
    let html = match dom_html {
        Some(html) => html,
        None => ctx
            .owner
            .response_body_text(&response.request_id)
            .await
            .filter(|html| !html.is_empty())?,
    };
    let content_type = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map_or_else(
            || "text/html; charset=utf-8".to_owned(),
            |(_, value)| value.clone(),
        );
    Some(FirstServedDocument {
        url: response.url.clone(),
        status: response.status,
        content_type,
        html,
    })
}

/// Waits for the Consent prompt runner's first-pass verdict (both main frame
/// and any child frames / OOPIFs) on the reloaded Wall refetch document and
/// returns `true` when a withholding Consent wall (`consent_required`) was
/// left, consuming it (and any `ask` state) so `complete_settled_navigation`
/// does not raise `blocked(consent_required)` or a Human pause over the
/// restored first-served page (ADR 0052; #1071).
async fn reloaded_withholding_consent_wall(ctx: &WallContext<'_>, reloaded_loader: &str) -> bool {
    if ctx.owner.has_consent_runner()
        && ConsentHandling::of(&ctx.run.identity) != ConsentHandling::Off
    {
        let clock = ctx.run.identity.clock();
        let main_end = clock.now() + ctx.driver.action_deadline().duration();
        let wait_limit = main_end.saturating_duration_since(clock.now());
        let _ = ctx
            .owner
            .wait_consent_started(reloaded_loader, wait_limit, clock)
            .await;
        let detecting = Reads::of(CdpPage::of(ctx.driver))
            .in_page_if_readable::<_, String>(
                CONSENT_DETECTING_READ,
                &Value::Null,
                "wall.refetch_consent_check",
            )
            .await
            .ok()
            .flatten();
        // S9b: mark the main frame detected ONLY when `CONSENT_DETECTING_READ`
        // returns `"detecting"` (never `"none"` or `"settled"`), so a
        // child-only CMP iframe never stalls main `FirstPass`.
        if detecting.as_deref() == Some("detecting") {
            ctx.owner
                .note_consent_detected_in_frame(ctx.driver.main_frame(), Some(reloaded_loader));
        }
        let child_end = main_end.min(clock.now() + REFETCH_CHILD_CONSENT_WAIT);
        let _ = ctx
            .owner
            .await_refetch_consent_verdict_until(reloaded_loader, main_end, child_end, clock)
            .await;
    }
    ctx.owner
        .take_consent_wall_for_loader(reloaded_loader)
        .is_some()
}

fn mark_restored_judged(ctx: &WallContext<'_>, restored: &ArrivedDocument) {
    ctx.owner
        .mark_document_judged(&restored.response.request_id);
    if let Some(loader) = restored.loader.as_deref() {
        ctx.owner.mark_document_judged(loader);
        let _ = ctx.owner.take_consent_wall_for_loader(loader);
    }
}

/// Stops loading on a refused Wall refetch, restores the first-served document
/// through a 3-stage window-destroying cross-document navigation (destroying
/// any refused `LocalDOMWindow` and scheduled reload timers even under
/// `replaceState`/`pushState`/`#hash` mutations), marks the resulting document
/// judged, clears any Consent wall left by the refused document, discards
/// pending cache state, and records the domain's refetch stop (ADR 0052;
/// #1071).
async fn refuse_and_restore(
    ctx: &WallContext<'_>,
    refetch_guard: &WallRefetchGuard,
    refusal: RefetchRefusal<'_>,
) {
    let RefetchRefusal {
        first_response,
        reloaded_url,
        reloaded_loader,
        first_served,
        domain,
        cause,
    } = refusal;
    let cdp = CdpPage::of(ctx.driver);
    let _ = cdp.stop_loading().await;
    refetch_guard.suppress_reloads();
    if let Some(served) = first_served {
        // I2.1: prefer live frame URL (`Page.navigatedWithinDocument` updates
        // `current_url`, whereas `reloaded_url` is the stale HTTP URL).
        let current_url = ctx
            .owner
            .current_url()
            .or_else(|| reloaded_url.map(str::to_owned));
        // I2.2 S8: exact match (including `#fragment`) before using `Page.reload`.
        let exact_same_url = current_url.as_deref() == Some(served.url.as_str());
        let restored_by_navigation = if ctx.owner.ensure_fetch().await.is_ok()
            && refetch_guard.begin_restore(
                &served.url,
                served.status,
                served.content_type.clone(),
                served.html.as_bytes(),
            ) {
            // Stage 1: `Page.reload` on exact URL match, else `Page.navigate(&served.url)`.
            let stage1 = cdp
                .restore_document_via_navigation(exact_same_url, &served.url)
                .await;
            if let Ok(Some(restored)) = stage1 {
                mark_restored_judged(ctx, &restored);
                true
            } else {
                // Stage 2: if Stage 1 used `Page.reload` and failed (late
                // `replaceState`/`pushState` race), retry `Page.navigate(&served.url)`.
                let stage2 = if exact_same_url {
                    cdp.restore_document_via_navigation(false, &served.url)
                        .await
                } else {
                    stage1
                };
                if let Ok(Some(restored)) = stage2 {
                    mark_restored_judged(ctx, &restored);
                    true
                } else if cdp
                    .restore_document_via_navigation(false, "about:blank")
                    .await
                    .is_ok()
                {
                    // Stage 3: `about:blank` committed a fresh blank document
                    // (destroying the refused `LocalDOMWindow` and all timers
                    // with zero network I/O); now navigate locally to `served.url`.
                    if let Ok(Some(restored)) = cdp
                        .restore_document_via_navigation(false, &served.url)
                        .await
                    {
                        mark_restored_judged(ctx, &restored);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        } else {
            false
        };
        if !restored_by_navigation {
            let _ = cdp.set_document_content(&served.html).await;
        }
    }
    if let Some((current_loader, current_response, _)) = ctx.owner.current_document() {
        ctx.owner.mark_document_judged(&current_response.request_id);
        let _ = ctx.owner.take_consent_wall_for_loader(&current_loader);
    }
    if let Some(loader) = reloaded_loader {
        let _ = ctx.owner.take_consent_wall_for_loader(loader);
    }
    ctx.owner.discard_cached_navigation();
    record_refetch_stop(
        ctx.run,
        ctx.session,
        ctx.page_id,
        &first_response.url,
        domain,
        cause,
    )
    .await;
    // Clear any page-level interception failure (e.g. `egress_refused` from a
    // refused 302 redirect or `data:` navigation) left during the refused
    // refetch so the restored first-served page's next call starts clean
    // (ADR 0052; #1071).
    refetch_guard.clear_refetch_failure();
}

async fn record_refetched_provenance(
    ctx: &WallContext<'_>,
    url: &str,
    domain: &str,
    kind: WallKind,
) {
    trace::provenance_with(&ctx.run.trace, || {
        json!({
            "action": "refetched_without_site_data",
            "page_id": ctx.page_id,
            "session_id": ctx.session,
            "url": url,
            "domain": domain,
            "wall": WallMarker { kind, vendor: None },
        })
    })
    .await;
}

/// Ends Wall refetching for every domain key reached by `response` (both
/// `response.url` and every hop in `response.redirect_chain`) when `session`
/// previously cleared site data for that domain and later hit any Block cause,
/// Challenge, or login page (ADR 0052:91-94; #1071).
pub(crate) async fn stop_refetch_if_session_cleared(
    run: &BrowserRun,
    session: &SessionId,
    page_id: &PageId,
    response: &PageResponse,
    cause: &str,
) {
    let urls = std::iter::once(response.url.as_str())
        .chain(response.redirect_chain.iter().map(|hop| hop.url.as_str()));
    for url in urls {
        let Some(domain) = domain_key(url) else {
            continue;
        };
        if run.walls.session_cleared(session, &domain) && !run.walls.is_stopped(&domain) {
            record_refetch_stop(run, session, page_id, &response.url, &domain, cause).await;
        }
    }
}

/// Records a stopped refetch in `RunWalls`, Provenance, and `RunIndex` so
/// `needs-you list` shows `wall_refetch_stopped` (ADR 0052; moved from #862).
pub(crate) async fn record_refetch_stop(
    run: &BrowserRun,
    session: &SessionId,
    page_id: &PageId,
    url: &str,
    domain: &str,
    cause: &str,
) {
    run.walls.mark_stopped(domain);
    trace::provenance_with(&run.trace, || {
        json!({
            "action": "refetch_stopped",
            "page_id": page_id,
            "session_id": session,
            "url": url,
            "domain": domain,
            "cause": cause,
        })
    })
    .await;
    let _ = run
        .engine
        .run_index()
        .record_refetch_stop(&run.identity, domain.to_owned(), cause.to_owned())
        .await;
}

#[cfg(test)]
mod tests;
