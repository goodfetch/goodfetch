//! A crawl's policy for its attempts (ADRs 0003, 0080 and 0093): how long a
//! handler has, the lease that bounds it, how many work items the program
//! handles at once, and which failures are retried and how often, each read
//! from the Run's resolved settings (`timeout.handler`, `crawl.retry.max`,
//! `crawl.retry.handler_failed`, `crawl.retry.engine_panicked`,
//! `crawl.handler.concurrency`), resolved once
//! as the Run opens (ADR 0138), a Label's own `crawl.retry.handler_failed`
//! replacing the Run's for its requests (ADR 0104); and the Run's domain policy, which its
//! Frontier judges each seed and enqueue by.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::egress::{InvalidEntry, Policy};
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_HANDLER_CONCURRENCY, CRAWL_RETRY_ENGINE_PANICKED, CRAWL_RETRY_HANDLER_FAILED,
    CRAWL_RETRY_MAX, CRAWL_RETRY_RATE_LIMIT, TIMEOUT_HANDLER,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails};

/// How a crawl's attempts are bounded and retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CrawlPolicy {
    /// `timeout.handler`: how long a handler has for one attempt.
    pub(crate) handler_timeout: Duration,
    /// `crawl.retry.max`: how many times a work item is tried again.
    pub(crate) retry_max: u32,
    /// `crawl.retry.handler_failed`: whether a handler's own failure is
    /// retried.
    pub(crate) retry_handler_failed: bool,
    /// `crawl.retry.engine_panicked`: whether an attempt the engine's panic
    /// ended is retried (ADR 0148).
    pub(crate) retry_engine_panicked: bool,
    /// `crawl.retry.rate_limit`: whether an original plain document GET ending
    /// blocked on a live site 429 may be tried once more (ADR 0118).
    pub(crate) retry_rate_limit: bool,
    /// `crawl.handler.concurrency`: how many work items the program handles
    /// at once.
    pub(crate) handler_concurrency: usize,
}

impl CrawlPolicy {
    /// The policy `resolved` gives a Foxhound Run.
    pub(crate) fn of(resolved: &Resolved) -> Self {
        Self {
            handler_timeout: resolved.get(&TIMEOUT_HANDLER),
            retry_max: u32::try_from(resolved.get::<u64>(&CRAWL_RETRY_MAX)).unwrap_or(u32::MAX),
            retry_handler_failed: resolved.get(&CRAWL_RETRY_HANDLER_FAILED),
            retry_engine_panicked: resolved.get(&CRAWL_RETRY_ENGINE_PANICKED),
            retry_rate_limit: resolved.get(&CRAWL_RETRY_RATE_LIMIT),
            handler_concurrency: usize::try_from(resolved.get::<u64>(&CRAWL_HANDLER_CONCURRENCY))
                .unwrap_or(usize::MAX)
                .max(1),
        }
    }

    /// Applies any tightened Operator policy caps from `resolved` downward-only
    /// without widening a bound already held by this crawl (ADR 0031).
    pub(crate) fn tighten_from(&mut self, resolved: &Resolved) {
        let next = Self::of(resolved);
        self.handler_timeout = self.handler_timeout.min(next.handler_timeout);
        self.retry_max = self.retry_max.min(next.retry_max);
        self.retry_rate_limit &= next.retry_rate_limit;
        self.handler_concurrency = self.handler_concurrency.min(next.handler_concurrency);
    }

    /// A work item's lease: the handler's timeout plus a margin of the
    /// larger of 10 s and a tenth of it (spec #213).
    pub(crate) fn lease_length(&self) -> Duration {
        lease_for(self.handler_timeout)
    }

    /// The policy of a request whose Label sets `crawl.retry.handler_failed`
    /// to `retries_handler_failed`, or leaves it to the Run, `None` (ADR
    /// 0104).
    pub(crate) fn under_label(self, retries_handler_failed: Option<bool>) -> Self {
        Self {
            retry_handler_failed: retries_handler_failed.unwrap_or(self.retry_handler_failed),
            ..self
        }
    }

    /// Whether a work item tried `attempts` times may be tried again.
    pub(crate) fn may_retry(&self, attempts: u32) -> bool {
        attempts <= self.retry_max
    }
}

fn invalid_domain_policy(invalid: &InvalidEntry) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` holds `{}`, which is no host",
            invalid.setting, invalid.entry
        ),
        &SettingInvalidDetails {
            key: invalid.setting.to_owned(),
            layer: None,
            reason: format!("`{}` is no host", invalid.entry),
            limit: None,
            fix: None,
        },
    )
}

/// The Run's domain policy, `egress.allowed_domains` and
/// `egress.blocked_domains` as `resolved` holds them, which the Frontier
/// judges every seed and enqueue by (ADRs 0017 and 0093).
///
/// # Errors
///
/// `setting_invalid` for an entry that is no host.
fn domain_policy(resolved: &Resolved) -> Result<Policy, CallError> {
    Policy::of(resolved).map_err(|invalid| invalid_domain_policy(&invalid))
}

/// The Run's domain policy for a crawl: when `replaying` a Response recording
/// (ADR 0105) and `egress.allowed_domains` is empty (such as `TestEngine`'s
/// default empty allow-list), widens `allowed` to `*` while keeping every
/// other `Policy` field (`blocked`, `private_ranges`, `private_hosts`,
/// `resolved_ip_check`, `on_an_exposed_daemon`) intact; an explicit non-empty
/// `egress.allowed_domains` is preserved so disallowed domains are still
/// rejected with `NotAddedReason::DomainPolicy`.
///
/// # Errors
///
/// `setting_invalid` for an entry that is no host.
pub(crate) fn crawl_domain_policy(
    resolved: &Resolved,
    replaying: bool,
) -> Result<Policy, CallError> {
    let policy = domain_policy(resolved)?;
    if replaying && policy.has_empty_allow_list() {
        Ok(policy.allowing_every_host())
    } else {
        Ok(policy)
    }
}

/// The domain policy of the crawl `run_id`, resumed under `resolved`; one
/// that cannot be read, which its start would have refused, admits no seed
/// or enqueue, and is logged.
pub(crate) fn resumed_domain_policy(
    resolved: &Resolved,
    run_id: &RunId,
    replaying: bool,
) -> Policy {
    crawl_domain_policy(resolved, replaying).unwrap_or_else(|error| {
        tracing::error!(error = error.message(), %run_id, "the resumed crawl's domain policy could not be read: it admits no seed or enqueue");
        Policy::new(&[] as &[&str], &[] as &[&str])
            .expect("invariant: an empty domain policy reads")
    })
}

/// A lease that holds through a wait of `wait`: the wait plus a margin of
/// the larger of 10 s and a tenth of it (spec #213).
pub(crate) fn lease_for(wait: Duration) -> Duration {
    wait + (wait / 10).max(Duration::from_secs(10))
}

/// Opens a Response recording for replay from base64-encoded bytes (when sent
/// from a remote Client) or from `recording_path` on the engine's machine
/// (ADR 0105).
pub(crate) async fn open_replay_bytes_or_path(
    recording_path: &str,
    recording_bytes: Option<&str>,
    settings: &Resolved,
    context: &goodfetch_engine::CallContext,
) -> Result<goodfetch_engine::response_recording::Replayed, CallError> {
    if let Some(encoded) = recording_bytes {
        let bytes = data_encoding::BASE64
            .decode(encoded.as_bytes())
            .map_err(|error| {
                goodfetch_engine::response_recording::recording_invalid_error(
                    recording_path,
                    format!("invalid base64 recording bytes: {error}"),
                )
            })?;
        return context
            .engine()
            .open_replay_bytes(recording_path, bytes::Bytes::from(bytes), settings)
            .await;
    }
    context.engine().open_replay(recording_path, settings).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rstest::rstest;

    use super::CrawlPolicy;

    const POLICY: CrawlPolicy = CrawlPolicy {
        handler_timeout: Duration::from_mins(1),
        retry_max: 2,
        retry_handler_failed: false,
        retry_engine_panicked: true,
        retry_rate_limit: false,
        handler_concurrency: 16,
    };

    #[rstest]
    #[case::the_default_minute(Duration::from_mins(1), Duration::from_secs(70))]
    #[case::a_long_handler(Duration::from_mins(10), Duration::from_mins(11))]
    #[case::a_short_handler(Duration::from_secs(1), Duration::from_secs(11))]
    fn a_lease_lasts_the_handler_timeout_and_the_larger_of_ten_seconds_and_a_tenth(
        #[case] handler_timeout: Duration,
        #[case] lease: Duration,
    ) {
        let policy = CrawlPolicy {
            handler_timeout,
            ..POLICY
        };

        assert_eq!(policy.lease_length(), lease);
    }

    #[rstest]
    #[case::the_labels_own(Some(true), true)]
    #[case::the_runs(None, false)]
    fn a_labels_handler_retry_replaces_the_runs(
        #[case] label: Option<bool>,
        #[case] retried: bool,
    ) {
        assert_eq!(POLICY.under_label(label).retry_handler_failed, retried);
    }

    #[rstest]
    #[case::the_first_attempt(1, true)]
    #[case::the_last_retry(2, true)]
    #[case::after_two_retries(3, false)]
    fn two_retries_give_three_attempts(#[case] attempts: u32, #[case] retried: bool) {
        assert_eq!(POLICY.may_retry(attempts), retried);
    }

    #[test]
    fn crawl_domain_policy_widens_only_when_replaying_with_empty_allow_list() {
        use goodfetch_engine::egress::{Judgment, Request, RequestKind, judge};
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_protocol::catalog::Product;
        use goodfetch_protocol::settings::SettingsLayer;

        let make_resolved = |allowed: serde_json::Value| {
            let mut map = serde_json::Map::new();
            map.insert(
                "egress".to_owned(),
                serde_json::json!({ "allowed_domains": allowed }),
            );
            let layers = Layers {
                run: Values::read(SettingsLayer::Run, &map, Product::Foxhound)
                    .expect("valid values"),
                ..Layers::default()
            };
            resolve(&layers, Product::Foxhound, Product::Foxhound).expect("resolves")
        };

        let allowed_req = Request {
            url: "https://allowed.example/page",
            kind: RequestKind::Fetch,
        };
        let other_req = Request {
            url: "https://other.example/page",
            kind: RequestKind::Fetch,
        };

        let empty_resolved = make_resolved(serde_json::json!([]));

        // Non-replay with empty allow list refuses everything.
        let non_replay = super::crawl_domain_policy(&empty_resolved, false).expect("policy");
        assert!(matches!(
            judge(&other_req, &non_replay),
            Judgment::Refused(_)
        ));

        // Replay with empty allow list widens to allow any host.
        let replay_empty = super::crawl_domain_policy(&empty_resolved, true).expect("policy");
        assert!(matches!(
            judge(&other_req, &replay_empty),
            Judgment::Allowed(_)
        ));

        // Replay with an explicit non-empty allow list preserves it and rejects disallowed hosts.
        let explicit_resolved = make_resolved(serde_json::json!(["allowed.example"]));
        let replay_explicit = super::crawl_domain_policy(&explicit_resolved, true).expect("policy");
        assert!(matches!(
            judge(&allowed_req, &replay_explicit),
            Judgment::Allowed(_)
        ));
        assert!(matches!(
            judge(&other_req, &replay_explicit),
            Judgment::Refused(_)
        ));
    }
}
