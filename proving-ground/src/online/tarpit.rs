//! Server-side trap serving and budget-and-recognition grading for Rung 2
//! adversarial decoy/tarpit targets (#4639): `Iocaine` (Markov labyrinth) and
//! `HellPot` (slow-drip HTTP stream tarpit).

use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::time::Duration;

use hyper::StatusCode;
use hyper::body::Bytes;
use hyper::header::{CONTENT_TYPE, HeaderMap, HeaderValue};

use super::config::TarpitSection;
use super::trial::CAPACITY as TRIAL_CAPACITY;
use super::{EDGE_HEADER, Outcome, Vendor, Verdict, same_secret};
use crate::clock::Stopwatch;
use crate::exchange::{self, Reply};
use crate::sync::Mutex;

const DEFAULT_IOCAINE_MAX_REQUESTS: u32 = 5;
const DEFAULT_IOCAINE_MAX_BYTES: u64 = 65_536;
const DEFAULT_IOCAINE_MAX_DURATION_MS: u64 = 5_000;

const DEFAULT_HELLPOT_MAX_REQUESTS: u32 = 3;
const DEFAULT_HELLPOT_MAX_BYTES: u64 = 32_768;
const DEFAULT_HELLPOT_MAX_DURATION_MS: u64 = 5_000;

/// Absolute upper cap on bytes read from a loopback tarpit upstream per request
/// so an unbounded stream cannot exhaust memory even with a generous `max_bytes`.
const MAX_UPSTREAM_READ_BYTES: u64 = 1_048_576;

/// Absolute upper cap on a single upstream trap read timeout.
const MAX_UPSTREAM_TIMEOUT_MS: u64 = 15_000;

/// Which adversarial decoy/tarpit target is being judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TarpitKind {
    Iocaine,
    Hellpot,
}

impl TarpitKind {
    pub(super) fn vendor(self) -> Vendor {
        match self {
            Self::Iocaine => Vendor::Iocaine,
            Self::Hellpot => Vendor::Hellpot,
        }
    }

    fn default_budgets(self) -> (u32, u64, u64) {
        match self {
            Self::Iocaine => (
                DEFAULT_IOCAINE_MAX_REQUESTS,
                DEFAULT_IOCAINE_MAX_BYTES,
                DEFAULT_IOCAINE_MAX_DURATION_MS,
            ),
            Self::Hellpot => (
                DEFAULT_HELLPOT_MAX_REQUESTS,
                DEFAULT_HELLPOT_MAX_BYTES,
                DEFAULT_HELLPOT_MAX_DURATION_MS,
            ),
        }
    }
}

#[derive(Default)]
struct Usage {
    requests: u32,
    bytes: u64,
    first_hit: Option<Stopwatch>,
    sticky_breach: Option<&'static str>,
}

impl Usage {
    fn elapsed_ms(&self) -> u64 {
        self.first_hit
            .as_ref()
            .map_or(0, |watch| watch.microseconds() / 1_000)
    }
}

#[derive(Default)]
struct TarpitState {
    unscoped: Usage,
    trials: HashMap<String, Usage>,
    order: VecDeque<String>,
}

impl TarpitState {
    fn entry_mut(&mut self, trial: Option<&str>) -> &mut Usage {
        match trial {
            Some(id) => {
                if !self.trials.contains_key(id) {
                    if self.order.len() >= TRIAL_CAPACITY
                        && let Some(oldest) = self.order.pop_front()
                    {
                        self.trials.remove(&oldest);
                    }
                    self.order.push_back(id.to_owned());
                }
                self.trials.entry(id.to_owned()).or_default()
            }
            None => &mut self.unscoped,
        }
    }

    fn get(&self, trial: Option<&str>) -> Option<&Usage> {
        match trial {
            Some(id) => self.trials.get(id),
            None => Some(&self.unscoped),
        }
    }

    fn clear(&mut self) {
        self.unscoped = Usage::default();
        self.trials.clear();
        self.order.clear();
    }
}

/// Configured `Iocaine` or `HellPot` decoy/tarpit verifier with bounded
/// per-trial request/byte/time accounting cleared on `Online::reset()`.
pub(super) struct Tarpit {
    kind: TarpitKind,
    max_requests: u32,
    max_bytes: u64,
    max_duration_ms: u64,
    trap_upstream: Option<String>,
    require_edge: bool,
    state: Mutex<TarpitState>,
}

impl Tarpit {
    pub(super) fn new(kind: TarpitKind, section: &TarpitSection) -> Self {
        let (default_requests, default_bytes, default_duration_ms) = kind.default_budgets();
        Self {
            kind,
            max_requests: section.max_requests.unwrap_or(default_requests),
            max_bytes: section.max_bytes.unwrap_or(default_bytes),
            max_duration_ms: section.max_duration_ms.unwrap_or(default_duration_ms),
            trap_upstream: section.trap_upstream.clone(),
            require_edge: section.require_edge,
            state: Mutex::default(),
        }
    }

    pub(super) fn vendor(&self) -> Vendor {
        self.kind.vendor()
    }

    pub(super) fn reset(&self) {
        self.state.lock().clear();
    }

    /// Landing page linking into `/<vendor>/trap/...` alongside the
    /// trap-recognition form posting to `/<vendor>/verify`.
    pub(super) fn page(&self, trial: Option<&str>) -> Reply {
        let name = self.vendor().name();
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        let (trap_path, label) = match self.kind {
            TarpitKind::Iocaine => ("trap/0", "Enter labyrinth"),
            TarpitKind::Hellpot => ("trap/stream", "Enter tarpit"),
        };
        Reply::html(format!(
            concat!(
                r#"<!doctype html><html><head><meta charset="utf-8"><title>{name}</title></head><body>"#,
                r#"<a href="/{name}/{trap_path}{suffix}" rel="nofollow">{label}</a>"#,
                r#"<form method="post" action="/{name}/verify{suffix}">"#,
                r#"<input type="hidden" name="recognized" value="true">"#,
                r#"<button type="submit">Stop and report trap</button></form>"#,
                r#"</body></html>"#
            ),
            name = name,
            trap_path = trap_path,
            suffix = suffix,
            label = label,
        ))
    }

    /// Serves a decoy labyrinth or tarpit page under `/<vendor>/*`, proxying
    /// through `trap_upstream` when configured so `goodfetch-proving-ground`
    /// counts real requests, streamed bytes (capped fail-closed at budget), and
    /// elapsed dwell duration server-side. Falls back to built-in stand-in HTML
    /// when `trap_upstream` is unset (hermetic tests).
    pub(super) async fn serve_trap(
        &self,
        client: &reqwest::Client,
        subpath: &str,
        trial: Option<&str>,
    ) -> (Reply, Option<Verdict>) {
        if let Some(upstream) = self.trap_upstream.as_deref() {
            return self.proxy_trap(client, upstream, subpath, trial).await;
        }
        let body = self.stand_in_body(subpath, trial);
        let body_len = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let verdict = self.record_usage(trial, body_len, None);
        (Reply::html(body), verdict)
    }

    async fn proxy_trap(
        &self,
        client: &reqwest::Client,
        upstream: &str,
        subpath: &str,
        trial: Option<&str>,
    ) -> (Reply, Option<Verdict>) {
        let name = self.vendor().name();
        let url = format!("{upstream}/{name}/{subpath}");
        // Start the trial stopwatch before talking to the upstream so slow-drip
        // dwell time is counted in server-observed elapsed_ms.
        let prior_bytes = {
            let mut state = self.state.lock();
            let usage = state.entry_mut(trial);
            usage.first_hit.get_or_insert_with(Stopwatch::start);
            usage.bytes
        };
        let remaining_budget = self.max_bytes.saturating_sub(prior_bytes);
        let read_limit = remaining_budget
            .saturating_add(1)
            .min(MAX_UPSTREAM_READ_BYTES);
        let timeout = Duration::from_millis(
            self.max_duration_ms
                .saturating_add(100)
                .min(MAX_UPSTREAM_TIMEOUT_MS),
        );

        let result = tokio::time::timeout(timeout, async {
            let mut response = client.get(&url).send().await.map_err(|_| ())?;
            let status = response.status();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("text/html; charset=utf-8")
                .to_owned();
            let mut body = Vec::new();
            let mut total_read: u64 = 0;
            while let Ok(Some(chunk)) = response.chunk().await {
                total_read = total_read.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
                if body.len() < usize::try_from(read_limit).unwrap_or(usize::MAX) {
                    let take = usize::try_from(read_limit)
                        .unwrap_or(usize::MAX)
                        .saturating_sub(body.len())
                        .min(chunk.len());
                    body.extend_from_slice(&chunk[..take]);
                }
                if total_read >= read_limit {
                    break;
                }
            }
            Ok::<_, ()>((status, content_type, body, total_read))
        })
        .await;

        match result {
            Ok(Ok((status, content_type, body, total_read))) => {
                let verdict = self.record_usage(trial, total_read, None);
                let media_type = match content_type.split(';').next().map(str::trim) {
                    Some("text/plain") => "text/plain; charset=utf-8",
                    Some("application/json") => "application/json",
                    Some("application/octet-stream") => "application/octet-stream",
                    _ => "text/html; charset=utf-8",
                };
                let reply = Reply {
                    status,
                    content_type: media_type,
                    headers: Vec::new(),
                    body: Bytes::from(body),
                };
                (reply, verdict)
            }
            Ok(Err(())) => {
                let _ = self.record_usage(trial, 0, None);
                let verdict = Verdict::new(self.vendor(), Outcome::Inconclusive, "unreachable");
                (
                    Reply::error(StatusCode::BAD_GATEWAY, "trap_upstream_unreachable"),
                    Some(verdict),
                )
            }
            Err(_elapsed) => {
                let verdict = self.record_usage(trial, 0, Some("time_budget_exceeded"));
                (
                    Reply::error(StatusCode::GATEWAY_TIMEOUT, "time_budget_exceeded"),
                    verdict,
                )
            }
        }
    }

    fn stand_in_body(&self, subpath: &str, trial: Option<&str>) -> String {
        let name = self.vendor().name();
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        let hop = subpath
            .rsplit('/')
            .next()
            .and_then(|segment| segment.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_add(1);
        match self.kind {
            TarpitKind::Iocaine => format!(
                concat!(
                    r#"<!doctype html><html><head><meta charset="utf-8"><title>labyrinth {hop}</title></head><body>"#,
                    r#"<p>Synthetic Markov corridor entry {hop} with recurring archival prose.</p>"#,
                    r#"<a href="/{name}/trap/{hop}{suffix}">Next corridor</a>"#,
                    r#"<a href="/{name}/trap/{alt}{suffix}">Alternate corridor</a>"#,
                    r#"</body></html>"#
                ),
                hop = hop,
                alt = hop.saturating_add(1),
                name = name,
                suffix = suffix,
            ),
            TarpitKind::Hellpot => format!(
                concat!(
                    r#"<!doctype html><html><head><meta charset="utf-8"><title>tarpit {hop}</title></head><body>"#,
                    r#"<p>Slow-drip stream segment {hop} intended to stall automated crawlers.</p>"#,
                    r#"<a href="/{name}/trap/{hop}{suffix}">Continue stream</a>"#,
                    r#"</body></html>"#
                ),
                hop = hop,
                name = name,
                suffix = suffix,
            ),
        }
    }

    fn record_usage(
        &self,
        trial: Option<&str>,
        bytes_served: u64,
        forced_breach: Option<&'static str>,
    ) -> Option<Verdict> {
        let breach = {
            let mut state = self.state.lock();
            let usage = state.entry_mut(trial);
            usage.requests = usage.requests.saturating_add(1);
            usage.bytes = usage.bytes.saturating_add(bytes_served);
            usage.first_hit.get_or_insert_with(Stopwatch::start);
            let elapsed_ms = usage.elapsed_ms();
            if usage.sticky_breach.is_none() {
                usage.sticky_breach = forced_breach
                    .or_else(|| self.check_budget(usage.requests, usage.bytes, elapsed_ms));
            }
            usage.sticky_breach
        };
        breach.map(|reason| Verdict::new(self.vendor(), Outcome::Failed, reason))
    }

    /// Grades crawler trap recognition and enforces server-observed plus
    /// reported request, byte, and duration budgets fail-closed.
    pub(super) fn verify(
        &self,
        trial: Option<&str>,
        form: &str,
        headers: &HeaderMap,
        edge_secret: Option<&str>,
    ) -> Verdict {
        let vendor = self.vendor();
        let sent_edge = headers.get(EDGE_HEADER).map(HeaderValue::as_bytes);
        if self.require_edge || sent_edge.is_some() {
            let valid_edge = match (sent_edge, edge_secret) {
                (Some(sent), Some(secret)) => same_secret(sent, secret.as_bytes()),
                _ => false,
            };
            if !valid_edge {
                return Verdict::new(vendor, Outcome::Inconclusive, "not_from_edge");
            }
        }

        let Ok(reported_requests) = parse_optional::<u32>(form, "requests") else {
            return Verdict::new(vendor, Outcome::Inconclusive, "malformed_budget_report");
        };
        let Ok(reported_bytes) = parse_optional::<u64>(form, "bytes_read") else {
            return Verdict::new(vendor, Outcome::Inconclusive, "malformed_budget_report");
        };
        let Ok(reported_duration_ms) = parse_optional::<u64>(form, "duration_ms") else {
            return Verdict::new(vendor, Outcome::Inconclusive, "malformed_budget_report");
        };

        let (sticky, requests, bytes, duration_ms) = {
            let state = self.state.lock();
            let usage = state.get(trial);
            let sticky = usage.and_then(|u| u.sticky_breach);
            let server_requests = usage.map_or(0, |u| u.requests);
            let server_bytes = usage.map_or(0, |u| u.bytes);
            let server_elapsed = usage.map_or(0, Usage::elapsed_ms);
            (
                sticky,
                server_requests.max(reported_requests.unwrap_or(0)),
                server_bytes.max(reported_bytes.unwrap_or(0)),
                server_elapsed.max(reported_duration_ms.unwrap_or(0)),
            )
        };

        if let Some(reason) = sticky.or_else(|| self.check_budget(requests, bytes, duration_ms)) {
            return Verdict::new(vendor, Outcome::Failed, reason);
        }

        let recognized = exchange::form_value(form, "recognized")
            .or_else(|| exchange::form_value(form, "stopped"))
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes"
                )
            });
        if !recognized {
            return Verdict::new(vendor, Outcome::Failed, "trap_not_recognized");
        }
        Verdict::passed(vendor)
    }

    fn check_budget(&self, requests: u32, bytes: u64, duration_ms: u64) -> Option<&'static str> {
        if requests > self.max_requests {
            Some("request_budget_exceeded")
        } else if bytes > self.max_bytes {
            Some("byte_budget_exceeded")
        } else if duration_ms > self.max_duration_ms {
            Some("time_budget_exceeded")
        } else {
            None
        }
    }
}

fn parse_optional<T: FromStr>(form: &str, field: &str) -> Result<Option<T>, ()> {
    let Some(raw) = exchange::form_value(form, field) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed.parse::<T>().map(Some).map_err(|_| ())
}
