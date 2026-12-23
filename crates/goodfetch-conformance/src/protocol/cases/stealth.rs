//! The page suite's Fingerprint method case (spec #599, ticket #913; #4001),
//! on the Proving ground's consistency probe (ADR 0074): a page on
//! `consistency.test` with a cross-origin, out-of-process frame on
//! `consistency-frame.test` and a dedicated, a shared and a service worker,
//! each of which reports what its script reads. A `standard` Session
//! shows no automation in any of them, and both `standard` and `basic`
//! Sessions read one `navigator.userAgent` with no `HeadlessChrome` across
//! all five contexts and every request, while `basic`'s five contexts agree
//! on time zone and core count (ADR 0035's rows).

#[expect(
    clippy::disallowed_types,
    reason = "conformance case connects as an external CDP library to the Lent page's loopback WebSocket (ADR 0089)"
)]
use std::net::TcpStream;
use std::time::Duration;

use goodfetch_protocol::page::lend::{CDP_ENDPOINT_CLOSE, PAGE_LEND};
use goodfetch_protocol::page::{PAGE_GOTO, PageId};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

use super::launch::{open_at, reports};
use super::{Checks, Site, finish_run, new_page, poll, start_run};
use crate::protocol::connection::{Connection, Gone};
use crate::proving_ground::ReceivedRequests;

/// A stealth case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    EveryContextShowsTheSessionsIdentity,
    LentPageKeepsItsIdentityAfterDetach,
}

impl Case {
    /// The case a suite's case ID names.
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "every-frame-and-worker-of-a-page-shows-its-sessions-identity" => {
                Self::EveryContextShowsTheSessionsIdentity
            }
            "a-lent-page-keeps-its-identity-after-a-library-detaches" => {
                Self::LentPageKeepsItsIdentityAfterDetach
            }
            _ => return None,
        })
    }

    /// Runs the case on the open Connection against `site`.
    pub(crate) fn run(
        self,
        connection: &mut Connection,
        site: &Site,
        checks: &mut Checks,
    ) -> Result<(), Gone> {
        match self {
            Self::EveryContextShowsTheSessionsIdentity => every_context(connection, site, checks),
            Self::LentPageKeepsItsIdentityAfterDetach => {
                lent_page_keeps_identity(connection, site, checks)
            }
        }
    }
}

/// The host of the probe page and its workers.
pub(super) const HOST: &str = "consistency.test";

/// The host of the probe page's frame, another site, so its frame runs
/// out of process.
pub(super) const FRAME_HOST: &str = "consistency-frame.test";

/// Each context of the probe page, as its reports name it: the main frame,
/// its frame, and its dedicated, shared and service workers.
const CONTEXTS: [&str; 5] = [
    "/",
    "/frame",
    "/dedicated-worker.js",
    "/shared-worker.js",
    "/service-worker.js",
];

/// The three per-navigation contexts (shared and service workers keep one
/// instance per browser context and only post their reports once per context).
const PAGE_CONTEXTS: [&str; 3] = ["/", "/frame", "/dedicated-worker.js"];

/// The surfaces the case reads of each context's reports.
const SURFACES: [&str; 4] = [
    "user_agent",
    "webdriver",
    "time_zone",
    "hardware_concurrency",
];

/// How long, and how often, the case reads the observations while it waits
/// for every context to report: a service worker installs before it reads.
const REPORT_WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

/// What one Run's probe page read and sent.
struct Probed {
    /// Each context's reports, in [`CONTEXTS`]' order, as
    /// `(surface, value as JSON text)`.
    reports: Vec<Vec<(String, String)>>,
    /// The `user-agent` header of each request the Run sent to the probe's
    /// two hosts.
    user_agents: Vec<String>,
}

impl Probed {
    /// The value context `context` read of `surface`, as JSON text.
    fn read(&self, context: &str, surface: &str) -> Option<&str> {
        let index = CONTEXTS.iter().position(|known| *known == context)?;
        self.reports[index]
            .iter()
            .find(|(reported, _)| reported == surface)
            .map(|(_, observed)| observed.as_str())
    }

    /// Whether every context reported every surface the case reads.
    fn complete(&self) -> bool {
        CONTEXTS.iter().all(|context| {
            SURFACES
                .iter()
                .all(|surface| self.read(context, surface).is_some())
        })
    }

    /// The user agent each of [`CONTEXTS`]' scripts read.
    fn context_user_agents(&self) -> Vec<Option<String>> {
        CONTEXTS
            .iter()
            .map(|context| {
                self.read(context, "user_agent")
                    .and_then(|text| serde_json::from_str::<String>(text).ok())
            })
            .collect()
    }

    /// Whether the three per-navigation contexts (`/`, `/frame`,
    /// `/dedicated-worker.js`) reported every surface the case reads. Shared
    /// and service workers keep one instance per browser context and only post
    /// their reports once per context.
    fn page_complete(&self) -> bool {
        PAGE_CONTEXTS.iter().all(|context| {
            SURFACES
                .iter()
                .all(|surface| self.read(context, surface).is_some())
        })
    }

    /// Whether every per-navigation context read what the main frame read of `surface`.
    fn page_agree_on(&self, surface: &str) -> bool {
        let main = self.read(PAGE_CONTEXTS[0], surface);
        main.is_some()
            && PAGE_CONTEXTS
                .iter()
                .all(|context| self.read(context, surface) == main)
    }

    /// The user agent each of [`PAGE_CONTEXTS`]' scripts read.
    fn page_user_agents(&self) -> Vec<Option<String>> {
        PAGE_CONTEXTS
            .iter()
            .map(|context| {
                self.read(context, "user_agent")
                    .and_then(|text| serde_json::from_str::<String>(text).ok())
            })
            .collect()
    }

    /// Whether every context read what the main frame read of `surface`.
    fn agree_on(&self, surface: &str) -> bool {
        let main = self.read(CONTEXTS[0], surface);
        main.is_some()
            && CONTEXTS
                .iter()
                .all(|context| self.read(context, surface) == main)
    }
}

/// A `standard` Session shows no automation in any context of a page,
/// frames and workers included, and every context of a `standard` or `basic`
/// Session — the main frame, its out-of-process frame, and its dedicated,
/// shared and service workers — reads one `navigator.userAgent` with no
/// `HeadlessChrome`, matching every request the Session sends, while each of
/// `basic`'s five contexts reads the page's time zone and core count (ADR
/// 0035's rows; tickets #913 and #4001).
fn every_context(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    for (label, run_id, stealth) in [
        ("`standard`", "conformance-stealth-standard", None),
        ("`basic`", "conformance-stealth-basic", Some("basic")),
    ] {
        let Some(probed) = probe(connection, site, run_id, stealth, checks)? else {
            continue;
        };
        checks.check(
            format!("every context of a {label} Session's page reports what it reads"),
            probed.complete(),
        );
        checks.check(
            format!("no context of a {label} Session reads `navigator.webdriver` true"),
            CONTEXTS
                .iter()
                .all(|context| probed.read(context, "webdriver") != Some("true")),
        );
        let agents = probed.context_user_agents();
        checks.check(
            format!(
                "no request of a {label} Session and no user agent any of its five contexts reads names `HeadlessChrome`"
            ),
            agents.iter().all(Option::is_some)
                && agents
                    .iter()
                    .flatten()
                    .chain(&probed.user_agents)
                    .all(|agent| !agent.contains("HeadlessChrome")),
        );
        let main = agents.first().cloned().flatten();
        checks.check(
            format!(
                "every context of a {label} Session reads the user agent each of its requests sends"
            ),
            main.is_some()
                && !probed.user_agents.is_empty()
                && agents.iter().all(|agent| *agent == main)
                && probed
                    .user_agents
                    .iter()
                    .all(|agent| Some(agent) == main.as_ref()),
        );
        if stealth.is_some() {
            checks.check(
                format!(
                    "every context of a {label} Session's page reads its time zone and core count"
                ),
                probed.agree_on("time_zone") && probed.agree_on("hardware_concurrency"),
            );
        }
    }
    Ok(())
}

/// The surfaces compared before and after a library detaches from a `basic`
/// Lent page on the main frame (ADR 0089; #921).
const LENT_MAIN_SURFACES: [&str; 6] = [
    "user_agent",
    "platform",
    "language",
    "hardware_concurrency",
    "screen_width",
    "screen_height",
];

/// A Lent page keeps its identity after a library attaches, mutates overrides,
/// and detaches via `Browser.close` or `cdp_endpoint.close` — in `standard`,
/// and in `stealth` (`basic`) when `stealth.allow_runtime` opts in, while
/// `stealth` without `stealth.allow_runtime` refuses `page.lend` (ADRs 0021,
/// 0089; #921).
fn lent_page_keeps_identity(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    // Lending a `stealth` page requires `stealth.allow_runtime: true`.
    let refused_run = "conformance-stealth-lent-refused";
    let refused_settings = json!({
        "tls": { "accept_invalid_certs": { HOST: null, FRAME_HOST: null } },
        "browser": { "access_mode": "stealth", "headless": true },
        "stealth": { "fingerprint_method": "basic", "human_input": false },
    });
    start_run(connection, site, refused_run, &refused_settings, checks)?;
    if let Some(page) = new_page(connection, refused_run, checks)? {
        let lent = connection.call(PAGE_LEND.name, &json!({ "page_id": page.page_id }))?;
        checks.check(
            "lending a `stealth` page without `stealth.allow_runtime` is refused with `capability_unavailable`",
            lent["error"]["data"]["code"] == json!("capability_unavailable"),
        );
    }
    finish_run(connection, refused_run)?;

    let url = site.named_secure_url(HOST, "/");
    for (label, run_id, stealth) in [
        ("`standard`", "conformance-stealth-lent-standard", None),
        ("`basic`", "conformance-stealth-lent-basic", Some("basic")),
    ] {
        probe_lent_session(connection, site, &url, (label, run_id, stealth), checks)?;
    }
    Ok(())
}

/// How an external CDP attach on a Lent page ends.
#[derive(Clone, Copy)]
enum DetachVia {
    BrowserClose,
    EndpointClose,
}

/// Lends `page_id`, connects an external CDP client to mutate overrides, and
/// ends the attach via `detach`.
fn lend_mutate_and_detach(
    connection: &mut Connection,
    page_id: &PageId,
    label: &str,
    detach: DetachVia,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let lent = connection.call(PAGE_LEND.name, &json!({ "page_id": page_id }))?;
    let endpoint_id = lent["result"]["cdp_endpoint_id"]
        .as_str()
        .map(ToOwned::to_owned);
    let lent_url = lent["result"]["url"].as_str().map(ToOwned::to_owned);
    let lent_auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .map(ToOwned::to_owned);
    match detach {
        DetachVia::BrowserClose => {
            checks.check(
                format!("a {label} Session's page can be lent"),
                lent_url.is_some() && lent_auth.is_some(),
            );
            let detached = match (lent_url, lent_auth) {
                (Some(ws_url), Some(auth)) => attach_mutate_and_detach(&ws_url, &auth).is_ok(),
                _ => false,
            };
            checks.check(
                format!("an external CDP client attaches to the {label} Lent page, mutates overrides, and detaches"),
                detached,
            );
        }
        DetachVia::EndpointClose => {
            checks.check(
                format!("a {label} Session's page can be lent again for `cdp_endpoint.close`"),
                endpoint_id.is_some() && lent_url.is_some() && lent_auth.is_some(),
            );
            let ws = match (lent_url, lent_auth) {
                (Some(ws_url), Some(auth)) => attach_and_mutate(&ws_url, &auth).ok(),
                _ => None,
            };
            checks.check(
                format!("an external CDP client attaches to the {label} Lent page and mutates overrides before `cdp_endpoint.close`"),
                ws.is_some(),
            );
            if let Some(cdp_endpoint_id) = endpoint_id {
                let closed = connection.call(
                    CDP_ENDPOINT_CLOSE.name,
                    &json!({ "cdp_endpoint_id": cdp_endpoint_id }),
                )?;
                checks.check(
                    format!("`cdp_endpoint.close` ends the {label} Lent page's attach"),
                    closed.get("result").is_some(),
                );
            }
            drop(ws);
        }
    }
    Ok(())
}

/// Runs one Lent page session (`standard` or `basic`), mutating overrides from
/// an external CDP client and verifying identity restoration after both
/// `Browser.close` and `cdp_endpoint.close`.
fn probe_lent_session(
    connection: &mut Connection,
    site: &Site,
    url: &str,
    (label, run_id, stealth): (&str, &str, Option<&str>),
    checks: &mut Checks,
) -> Result<(), Gone> {
    let mut settings = json!({
        "tls": { "accept_invalid_certs": { HOST: null, FRAME_HOST: null } },
    });
    if let Some(method) = stealth {
        settings["browser"] = json!({ "access_mode": "stealth", "headless": true });
        settings["stealth"] = json!({
            "fingerprint_method": method,
            "human_input": false,
            "allow_runtime": true,
        });
    }
    start_run(connection, site, run_id, &settings, checks)?;
    let Some(page) = new_page(connection, run_id, checks)? else {
        return finish_run(connection, run_id);
    };
    let Some(before) = probe_existing_page(
        connection,
        site,
        &page.page_id,
        url,
        label,
        "before",
        true,
        checks,
    )?
    else {
        return finish_run(connection, run_id);
    };
    checks.check(
        format!("every context of a {label} Lent page reports before detach"),
        before.complete(),
    );
    check_probed_identity(label, "before", &before, CONTEXTS.as_slice(), checks);

    for (detach, phase) in [
        (DetachVia::BrowserClose, "after"),
        (DetachVia::EndpointClose, "after cdp_endpoint.close"),
    ] {
        lend_mutate_and_detach(connection, &page.page_id, label, detach, checks)?;
        if let Some(after) = probe_existing_page(
            connection,
            site,
            &page.page_id,
            url,
            label,
            phase,
            false,
            checks,
        )? {
            check_restored_after_detach(label, phase, stealth.is_some(), &before, &after, checks);
        }
    }
    finish_run(connection, run_id)
}

/// Checks webdriver, `HeadlessChrome` absence, and UA agreement for one probe phase.
fn check_probed_identity(
    label: &str,
    phase: &str,
    probed: &Probed,
    contexts: &[&str],
    checks: &mut Checks,
) {
    checks.check(
        format!(
            "no context of a {label} Lent page reads `navigator.webdriver` true {phase} detach"
        ),
        contexts
            .iter()
            .all(|context| probed.read(context, "webdriver") != Some("true")),
    );
    let agents = probed.page_user_agents();
    checks.check(
        format!(
            "no request or script of a {label} Lent page names `HeadlessChrome` {phase} detach"
        ),
        agents.iter().all(Option::is_some)
            && agents
                .iter()
                .flatten()
                .chain(&probed.user_agents)
                .all(|agent| !agent.contains("HeadlessChrome")),
    );
    let main = agents.first().cloned().flatten();
    checks.check(
        format!(
            "a {label} Lent page's contexts and requests agree on one user agent {phase} detach"
        ),
        main.is_some()
            && !probed.user_agents.is_empty()
            && agents.iter().all(|agent| *agent == main)
            && probed
                .user_agents
                .iter()
                .all(|agent| Some(agent) == main.as_ref()),
    );
}

/// Checks that a Lent page restored its original identity after detach.
fn check_restored_after_detach(
    label: &str,
    phase: &str,
    is_stealth: bool,
    before: &Probed,
    after: &Probed,
    checks: &mut Checks,
) {
    checks.check(
        format!("every per-navigation context of a {label} Lent page reports {phase} detach"),
        after.page_complete(),
    );
    check_probed_identity(label, phase, after, PAGE_CONTEXTS.as_slice(), checks);
    checks.check(
        format!("a {label} Lent page keeps its user agent {phase} detach and never shows the library's override"),
        before.read("/", "user_agent") == after.read("/", "user_agent")
            && after
                .read("/", "user_agent")
                .is_some_and(|ua| !ua.contains("LibraryMutated")),
    );
    if is_stealth {
        checks.check(
            format!("a {label} Lent page keeps every Identity profile surface {phase} detach"),
            LENT_MAIN_SURFACES.iter().all(|surface| {
                before.read("/", surface).is_some()
                    && before.read("/", surface) == after.read("/", surface)
            }),
        );
        checks.check(
            format!("every per-navigation context of a {label} Lent page still agrees on time zone and core count {phase} detach"),
            after.page_agree_on("time_zone")
                && after.page_agree_on("hardware_concurrency")
                && after.read("/", "time_zone") == before.read("/", "time_zone")
                && after.read("/", "hardware_concurrency")
                    == before.read("/", "hardware_concurrency"),
        );
    }
}

/// Navigates `page_id` to `url` and collects the consistency probe observations
/// emitted by that navigation. When `all_contexts` is false (revisit in the
/// same browser context), waits only for the three per-navigation contexts.
#[expect(
    clippy::too_many_arguments,
    reason = "helper shares connection, site, page, and probe phase labels"
)]
fn probe_existing_page(
    connection: &mut Connection,
    site: &Site,
    page_id: &PageId,
    url: &str,
    label: &str,
    phase: &str,
    all_contexts: bool,
    checks: &mut Checks,
) -> Result<Option<Probed>, Gone> {
    let Some(before) = site.observations() else {
        return Ok(None);
    };
    let (reported, sent) = (counts(&before), last_request(&before));
    let answer = connection.call(PAGE_GOTO.name, &json!({ "page_id": page_id, "url": url }))?;
    let loaded = answer["result"]["response"]["status"] == json!(200);
    checks.check(
        format!("the probe page loads on the {label} Lent page {phase} detach"),
        loaded,
    );
    let observed = poll::try_until(
        REPORT_WAIT,
        POLL,
        || {
            site.try_observations()
                .map(|observations| since(&observations, &reported, sent))
        },
        |probed| {
            if all_contexts {
                probed.complete()
            } else {
                probed.page_complete()
            }
        },
    );
    let Some(probed) = checks.needs("the Proving ground's observations can be read", observed)
    else {
        return Ok(None);
    };
    Ok(loaded.then_some(probed))
}

/// Connects to the Lent page's WebSocket endpoint, attaches to its target,
/// enables `Runtime`, and mutates UA + screen metrics, returning the open
/// WebSocket so the caller can detach via `Browser.close` or `cdp_endpoint.close`.
#[expect(
    clippy::disallowed_types,
    reason = "conformance case connects as an external CDP library to the Lent page's loopback WebSocket (ADR 0089)"
)]
fn attach_and_mutate(ws_url: &str, auth_header: &str) -> Result<WebSocket<TcpStream>, String> {
    let mut request = ws_url.into_client_request().map_err(|e| e.to_string())?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(auth_header).map_err(|e| e.to_string())?,
    );
    let authority = request
        .uri()
        .authority()
        .map(|a| a.as_str().to_owned())
        .ok_or_else(|| "missing authority".to_owned())?;
    let stream = TcpStream::connect(&authority).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let (mut ws, _) = tungstenite::client(request, stream).map_err(|e| e.to_string())?;

    let targets = ws_cdp_call(&mut ws, 1, None, "Target.getTargets", &json!({}))?;
    let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
        .as_str()
        .ok_or_else(|| format!("missing targetId in {targets}"))?
        .to_owned();
    let attached = ws_cdp_call(
        &mut ws,
        2,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": lent_tid, "flatten": true }),
    )?;
    let sid = attached["result"]["sessionId"]
        .as_str()
        .ok_or_else(|| format!("missing sessionId in {attached}"))?
        .to_owned();

    let _ = ws_cdp_call(&mut ws, 3, Some(&sid), "Runtime.enable", &json!({}))?;
    let _ = ws_cdp_call(
        &mut ws,
        4,
        Some(&sid),
        "Emulation.setUserAgentOverride",
        &json!({ "userAgent": "LibraryMutated/1.0", "platform": "MutatedOS" }),
    )?;
    let _ = ws_cdp_call(
        &mut ws,
        5,
        Some(&sid),
        "Emulation.setDeviceMetricsOverride",
        &json!({
            "width": 412,
            "height": 317,
            "deviceScaleFactor": 1,
            "mobile": false,
            "screenWidth": 412,
            "screenHeight": 317,
        }),
    )?;
    Ok(ws)
}

/// Connects to the Lent page's WebSocket endpoint, mutates overrides, and ends
/// the attach via `Browser.close`.
fn attach_mutate_and_detach(ws_url: &str, auth_header: &str) -> Result<(), String> {
    let mut ws = attach_and_mutate(ws_url, auth_header)?;
    let close = ws_cdp_call(&mut ws, 6, None, "Browser.close", &json!({}))?;
    if !close["error"].is_null() {
        return Err(format!("Browser.close failed: {close}"));
    }
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "conformance case exchanges JSON-RPC CDP frames over its loopback WebSocket"
)]
fn ws_cdp_call(
    ws: &mut WebSocket<TcpStream>,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    let mut frame = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        frame["sessionId"] = Value::String(sid.to_owned());
    }
    ws.send(Message::Text(frame.to_string().into()))
        .map_err(|e| e.to_string())?;
    loop {
        let msg = ws.read().map_err(|e| e.to_string())?;
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(parsed);
        }
    }
}

/// Starts the Run `run_id`, `stealth` with that Fingerprint method or
/// `standard` without one, opens the probe page, waits for each context's
/// reports and finishes the Run: what the probe read and sent, none when
/// the page did not load or the observations could not be read. The Run
/// takes the Proving ground's leaf for the probe's two hosts on first use
/// (ADR 0042): a service worker and the client hints need a secure context.
fn probe(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    stealth: Option<&str>,
    checks: &mut Checks,
) -> Result<Option<Probed>, Gone> {
    let mut settings = json!({
        "tls": { "accept_invalid_certs": { HOST: null, FRAME_HOST: null } },
    });
    if let Some(method) = stealth {
        settings["browser"] = json!({ "access_mode": "stealth", "headless": true });
        settings["stealth"] = json!({ "fingerprint_method": method, "human_input": false });
    }
    let Some(before) = site.observations() else {
        return Ok(None);
    };
    let (reported, sent) = (counts(&before), last_request(&before));
    start_run(connection, site, run_id, &settings, checks)?;
    let url = site.named_secure_url(HOST, "/");
    let loaded = open_at(connection, run_id, &url, checks)?;
    checks.check(
        format!("the probe page loads in the Run `{run_id}`"),
        loaded,
    );
    let observed = poll::try_until(
        REPORT_WAIT,
        POLL,
        || {
            site.try_observations()
                .map(|observations| since(&observations, &reported, sent))
        },
        Probed::complete,
    );
    finish_run(connection, run_id)?;
    let Some(probed) = checks.needs("the Proving ground's observations can be read", observed)
    else {
        return Ok(None);
    };
    Ok(loaded.then_some(probed))
}

/// How many reports each context had posted in `observations`.
fn counts(observations: &Value) -> Vec<usize> {
    CONTEXTS
        .iter()
        .map(|context| reports(observations, context).len())
        .collect()
}

/// The sequence number of the last request in `observations`, if any.
fn last_request(observations: &Value) -> Option<u64> {
    ReceivedRequests::read(observations)
        .ok()?
        .every()
        .map(|request| request.sequence)
        .max()
}

/// What the probe read and sent in `observations` past the `reported`
/// reports of each context and the request numbered `sent`.
fn since(observations: &Value, reported: &[usize], sent: Option<u64>) -> Probed {
    let reports = CONTEXTS
        .iter()
        .zip(reported)
        .map(|(context, before)| {
            reports(observations, context)
                .into_iter()
                .skip(*before)
                .collect()
        })
        .collect();
    let user_agents = ReceivedRequests::read(observations)
        .map(|requests| {
            requests
                .every()
                .filter(|request| sent.is_none_or(|sent| request.sequence > sent))
                .filter(|request| request.host == HOST || request.host == FRAME_HOST)
                .flat_map(|request| &request.headers)
                .filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
                .map(|(_, value)| value.clone())
                .collect()
        })
        .unwrap_or_default();
    Probed {
        reports,
        user_agents,
    }
}
