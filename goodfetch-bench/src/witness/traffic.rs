//! Site observations shared by validation and recorded comparisons.

use std::collections::BTreeMap;
use std::time::Instant;

use goodfetch_test_support::ReceivedRequests;
use serde_json::Value;

use super::raw_visit::{ExpectedRawGraph, POLITE_DOMAINS, PoliteSession, normalize_host};
use crate::adapter::AdapterTrialSpec;
use crate::competitor::GuaranteeAxis;
use crate::types::{DocumentCacheState, HttpClientEvidence, HttpScope, SiteTraffic};

/// Compare the controls a driver actually reported with this job's inputs.
/// Missing counters remain unknown. Server receipts are checked independently.
pub(crate) struct HttpJob {
    pub(crate) pages: u64,
    pub(crate) concurrency: u32,
    pub(crate) timeout_ms: u64,
    pub(crate) respect_robots: bool,
    pub(crate) guarantee: GuaranteeAxis,
}

impl HttpJob {
    pub(crate) fn for_adapter(spec: &AdapterTrialSpec, name: &str, service: bool) -> Option<Self> {
        if service || name == "collie" || !crate::types::is_http_scenario(&spec.scenario) {
            return None;
        }
        Some(Self {
            pages: spec.expected_pages,
            concurrency: spec.concurrency,
            timeout_ms: spec.timeout_ms,
            respect_robots: spec.respect_robots,
            guarantee: spec.guarantee_axis,
        })
    }

    pub(crate) fn discrepancy(
        &self,
        client: Option<&HttpClientEvidence>,
        delivered: bool,
    ) -> Option<&'static str> {
        let require_controls = delivered && self.guarantee == GuaranteeAxis::Matched;
        let Some(client) = client else {
            return require_controls.then_some("matched HTTP delivery lacks client settings");
        };
        let config = &client.settings;
        if require_controls
            && (config.worker_limit.is_none()
                || config.request_timeout_ms.is_none()
                || config.retry_limit.is_none()
                || config.client_scope.is_none()
                || config.policy_scope.is_none()
                || config.document_cache.is_none())
        {
            return Some("matched HTTP delivery lacks required client controls");
        }
        if config.worker_limit.is_some_and(|n| n != self.concurrency) {
            return Some("HTTP worker limit differs from the assigned concurrency");
        }
        if let Some(budget) = config.page_budget
            && (budget < self.pages || client.page_attempts.is_some_and(|n| n > budget))
        {
            return Some("HTTP attempt budget conflicts with the assigned or dispatched pages");
        }
        if self.guarantee != GuaranteeAxis::Matched {
            return None;
        }
        if config
            .request_timeout_ms
            .is_some_and(|n| n != self.timeout_ms)
        {
            return Some("matched HTTP request timeout differs from the job deadline");
        }
        if config
            .client_scope
            .is_some_and(|scope| !matches!(scope, HttpScope::Request | HttpScope::Job))
        {
            return Some("matched HTTP client must be scoped to the request or job");
        }
        if delivered && client.page_attempts.is_some_and(|n| n != self.pages) {
            return Some("matched HTTP delivery requires one page dispatch per requested page");
        }
        if config.retry_limit.is_some_and(|n| n > 0)
            || config.transport_retry_limit.is_some_and(|n| n > 0)
        {
            return Some("matched HTTP retries must be disabled");
        }
        if config.document_cache == Some(DocumentCacheState::Warm) {
            return Some("matched HTTP job started with a populated response cache");
        }
        if config.policy_scope.is_some_and(|scope| {
            if self.respect_robots {
                !matches!(scope, HttpScope::Job | HttpScope::Request)
            } else {
                scope != HttpScope::Disabled
            }
        }) {
            return Some("HTTP policy scope conflicts with the matched robots setting");
        }
        None
    }
}

pub(crate) fn site_traffic(
    observations: &Value,
    prior: Option<(&PoliteSession, Instant)>,
) -> Option<SiteTraffic> {
    let mut traffic = read_traffic(observations)?;
    if let Some((policies, began)) = prior {
        for (host, received) in policies.fresh_lookups(began) {
            if traffic.requests_by_host.contains_key(host)
                && !traffic.robots_by_host.contains_key(host)
            {
                traffic.prior_robots_lookups.insert(host.clone());
                if received {
                    traffic.prior_policy_origins.insert(host.clone());
                }
            }
        }
    }
    Some(traffic)
}

fn read_traffic(observations: &Value) -> Option<SiteTraffic> {
    if observations.get("mode").and_then(Value::as_str) == Some("benchmark_counters") {
        return compact_traffic(observations);
    }
    if observations
        .get("unrecorded_requests")
        .is_some_and(|count| count.as_u64() != Some(0))
    {
        return None;
    }
    let log = ReceivedRequests::read(observations).ok()?;
    let mut traffic = SiteTraffic {
        case_requests: log.of_the_case().count() as u64,
        ..SiteTraffic::default()
    };
    let mut events = Vec::new();
    let mut by_host = BTreeMap::<_, Vec<_>>::new();
    for req in log.every() {
        let host = normalize_host(&req.host);
        traffic.total_requests += 1;
        *traffic.requests_by_host.entry(host.clone()).or_default() += 1;
        if req.target == "/robots.txt" {
            *traffic.robots_by_host.entry(host.clone()).or_default() += 1;
        }
        let start = req.timing.arrived_microseconds;
        if let Some(end) = req.timing.answered_microseconds.filter(|end| *end >= start) {
            let pair = [(start, true), (end.max(start.saturating_add(1)), false)];
            events.extend(pair);
            by_host.entry(host).or_default().extend(pair);
        }
    }
    if events.len() as u64 == 2 * traffic.total_requests {
        traffic.peak_inflight = Some(peak(&mut events));
    }
    for (host, mut times) in by_host {
        if times.len() as u64 == 2 * traffic.requests_by_host.get(&host)? {
            traffic.peak_inflight_by_host.insert(host, peak(&mut times));
        }
    }
    Some(traffic)
}

/// Confirm the origin, count and policy requirements for one verified job.
pub(crate) fn confirms_job(traffic: &SiteTraffic, family: &str, size: u64, target: &str) -> bool {
    consistent_traffic(traffic) && covers_site(traffic, family, size, target)
}

fn consistent_traffic(traffic: &SiteTraffic) -> bool {
    let total = traffic
        .requests_by_host
        .values()
        .copied()
        .try_fold(0_u64, u64::checked_add);
    let valid_peak = |peak: u64| peak > 0 && peak <= traffic.total_requests;
    total == Some(traffic.total_requests)
        && traffic.case_requests <= traffic.total_requests
        && traffic.prior_robots_lookups.is_empty()
        && traffic.prior_policy_origins.is_empty()
        && traffic.peak_inflight.is_none_or(valid_peak)
        && traffic.peak_inflight_by_host.iter().all(|(host, peak)| {
            valid_peak(*peak)
                && traffic.peak_inflight.is_none_or(|total| *peak <= total)
                && traffic
                    .requests_by_host
                    .get(host)
                    .is_some_and(|requests| peak <= requests)
        })
}

fn covers_site(traffic: &SiteTraffic, family: &str, size: u64, target: &str) -> bool {
    let requests = &traffic.requests_by_host;
    if family == "polite" {
        let origins = size.min(POLITE_DOMAINS);
        // Page i is assigned to origin 1 + (i - 1) % POLITE_DOMAINS.
        return traffic.case_requests == size
            && requests.len() as u64 == origins
            && traffic.robots_by_host.len() as u64 == origins
            && (1..=origins).all(|n| {
                let host = format!("polite-{n}.localhost");
                let pages = 1 + (size - n) / POLITE_DOMAINS;
                let policies = traffic
                    .robots_by_host
                    .get(&host)
                    .copied()
                    .unwrap_or_default();
                // Only descriptive Default runs can reuse a cached policy.
                policies == 1
                    && pages
                        .checked_add(policies)
                        .is_some_and(|n| requests.get(&host) == Some(&n))
            });
    }
    let Some((host, _)) = target.split_once('/') else {
        return false;
    };
    if requests.len() != 1 || !requests.contains_key(host) || !traffic.robots_by_host.is_empty() {
        return false;
    }
    if !matches!(family, "rendered" | "browser") && traffic.case_requests != traffic.total_requests
    {
        return false;
    }
    match family {
        "raw" | "realistic" => {
            // Every page ending in 7 has a single required redirect.
            let redirects = size / 10 + u64::from(size % 10 >= 7);
            size.checked_add(redirects) == Some(traffic.total_requests)
        }
        // The live witness checks each URL. An automatic icon cannot
        // substitute for a missing script, font or page.
        "browser" => traffic.case_requests == ExpectedRawGraph::page_load().expected_pages,
        "rendered" => traffic.case_requests == size,
        _ => traffic.total_requests == size,
    }
}

fn peak(events: &mut [(u64, bool)]) -> u64 {
    // At a shared timestamp, departures precede arrivals.
    events.sort_unstable();
    let mut active: u64 = 0;
    let mut peak = 0;
    for &(_, arrival) in events.iter() {
        if arrival {
            active += 1;
            peak = peak.max(active);
        } else {
            active = active.saturating_sub(1);
        }
    }
    peak
}

fn compact_traffic(observations: &Value) -> Option<SiteTraffic> {
    let mut traffic = SiteTraffic {
        total_requests: observations.get("total_requests")?.as_u64()?,
        case_requests: observations.get("case_requests")?.as_u64()?,
        peak_inflight: observations.get("peak_inflight").and_then(Value::as_u64),
        ..SiteTraffic::default()
    };
    for (host, snapshot) in observations.get("hosts")?.as_object()? {
        let count = snapshot.get("requests")?.as_u64()?;
        if count == 0 {
            continue;
        }
        let host = normalize_host(host);
        if host == "realistic.localhost" {
            let micros = |key| snapshot.get(key).and_then(Value::as_u64).filter(|n| *n > 0);
            traffic.first_request_unix_micros = micros("first_request_unix_micros");
            traffic.steady_span_micros = micros("steady_span_micros");
        }
        if traffic
            .requests_by_host
            .insert(host.clone(), count)
            .is_some()
        {
            return None;
        }
        if let Some(peak) = snapshot.get("peak_inflight").and_then(Value::as_u64) {
            traffic.peak_inflight_by_host.insert(host.clone(), peak);
        }
        let robots = snapshot.get("robots_requests")?.as_u64()?;
        if robots > 0 {
            traffic.robots_by_host.insert(host, robots);
        }
    }
    Some(traffic)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::site_traffic;

    #[rstest::rstest]
    #[case::observed("realistic.localhost", 30, Some(30))]
    #[case::unrelated_site("other.localhost", 30, None)]
    #[case::missing_clock("realistic.localhost", 0, None)]
    fn crawl_milestones_require_the_expected_origin_and_positive_durations(
        #[case] origin: &str,
        #[case] us: u64,
        #[case] expected: Option<u64>,
    ) {
        let observations = json!({
            "mode": "benchmark_counters", "total_requests": 1000, "case_requests": 1000,
            "hosts": {(origin): {"requests": 1000, "robots_requests": 0,
                "first_request_unix_micros": us,
                "steady_span_micros": us
            }}
        });
        let value = serde_json::to_value(site_traffic(&observations, None).unwrap()).unwrap();
        assert_eq!(value["first_request_unix_micros"].as_u64(), expected);
        assert_eq!(value["steady_span_micros"].as_u64(), expected);
    }
}
