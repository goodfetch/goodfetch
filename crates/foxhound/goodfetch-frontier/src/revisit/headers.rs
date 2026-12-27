//! HTTP validators and site-imposed floors for a page or feed (ADR 0139).
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_engine::retry_after::{self, RetryAfter};

use super::RevisitRow;

/// The first value of each response header that affects the next visit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevisitHeaders {
    etag: Option<String>,
    last_modified: Option<String>,
    cache_control: Option<String>,
    expires: Option<String>,
    retry_after: Option<String>,
    date: Option<String>,
}

impl RevisitHeaders {
    /// Capture the relevant fields without retaining the rest of the response.
    #[must_use]
    pub fn read<'a>(fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut headers = Self::default();
        for (name, value) in fields {
            let field = if name.eq_ignore_ascii_case("etag") {
                &mut headers.etag
            } else if name.eq_ignore_ascii_case("last-modified") {
                &mut headers.last_modified
            } else if name.eq_ignore_ascii_case("cache-control") {
                &mut headers.cache_control
            } else if name.eq_ignore_ascii_case("expires") {
                &mut headers.expires
            } else if name.eq_ignore_ascii_case("retry-after") {
                &mut headers.retry_after
            } else if name.eq_ignore_ascii_case("date") {
                &mut headers.date
            } else {
                continue;
            };
            field.get_or_insert_with(|| value.to_owned());
        }
        headers
    }

    /// Read raw HTTP fields before a document exists, including on a 304.
    #[must_use]
    pub fn from_pairs(fields: &[(String, String)]) -> Self {
        Self::read(
            fields
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )
    }

    /// A 304 revalidates the previous representation. A full response can
    /// withdraw either validator even if the Page signature is identical.
    #[must_use]
    pub fn validators(&self, revalidated: Option<&RevisitRow>) -> (Option<String>, Option<String>) {
        (
            self.etag.clone().or_else(|| revalidated?.etag.clone()),
            self.last_modified
                .clone()
                .or_else(|| revalidated?.last_modified.clone()),
        )
    }

    /// Compute the earliest permitted revisit from this response and the
    /// active site-hint settings.
    #[must_use]
    pub fn site_hints(&self, switches: SiteHintSwitches, now_ms: u64) -> SiteHints {
        let date = self.date.as_deref();
        let mut floor: Option<u64> = None;
        let mut raise = |candidate: Option<u64>| {
            if let Some(ts) = candidate {
                floor = Some(floor.map_or(ts, |current| current.max(ts)));
            }
        };
        if switches.cache_control
            && let Some(cc) = self.cache_control.as_deref()
        {
            raise(cache_control_max_age_floor(cc, now_ms));
        }
        if switches.expires
            && let Some(exp) = self.expires.as_deref()
        {
            raise(expires_floor(exp, date, now_ms));
        }
        if switches.retry_after
            && let Some(ra) = self.retry_after.as_deref()
        {
            raise(retry_after_floor(ra, date, now_ms));
        }
        SiteHints {
            floor_at_ms: floor,
            ..SiteHints::default()
        }
    }
}

/// Per-header switches controlling which HTTP caching headers act as revisit
/// floors (`revisit.site_hints.*`, ADR 0139). All three are `true` by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiteHintSwitches {
    /// Respect `Cache-Control: max-age` as a revisit floor.
    pub cache_control: bool,
    /// Respect `Expires` as a revisit floor.
    pub expires: bool,
    /// Respect `Retry-After` as a revisit floor.
    pub retry_after: bool,
}

impl Default for SiteHintSwitches {
    fn default() -> Self {
        Self {
            cache_control: true,
            expires: true,
            retry_after: true,
        }
    }
}

/// Caching and freshness hints returned by the site (ADR 0139).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SiteHints {
    /// Earliest wall-clock timestamp (ms since Unix epoch) allowed by site
    /// caching headers (`Cache-Control: max-age`, `Expires`, `Retry-After`)
    /// or feed hints (`<ttl>`, `sy:updatePeriod`).
    pub floor_at_ms: Option<u64>,
    /// Optional initial revisit interval hint in milliseconds (for example from
    /// a sitemap entry's `<changefreq>` when `revisit.site_hints.changefreq` is
    /// enabled), applied on the URL's first visit and clamped to `[min, max]`.
    pub initial_interval_ms: Option<u64>,
    /// Observed new entries per week for `RevisitPolicy::EntryRate` (ADR 0139).
    pub entries_per_week: Option<f64>,
    /// Whether the source returned HTTP validators (`ETag` or `Last-Modified`),
    /// which allows `RevisitPolicy::EntryRate` to use its 15-minute floor
    /// instead of the 1-hour floor (ADR 0139).
    pub has_validators: bool,
}

fn cache_control_max_age_floor(header: &str, now_ms: u64) -> Option<u64> {
    for directive in header.split(',') {
        let Some((name, raw_val)) = directive.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("max-age") {
            let trimmed = raw_val.trim().trim_matches('"');
            let secs: u64 = trimmed.parse().ok()?;
            return (secs > 0).then(|| now_ms.saturating_add(secs.saturating_mul(1_000)));
        }
    }
    None
}

fn expires_floor(header: &str, date: Option<&str>, now_ms: u64) -> Option<u64> {
    let trimmed = header.trim_matches([' ', '\t']);
    // RFC 9111 §5.3: numeric values like `0` or `-1` mean already expired, not delta-seconds.
    if trimmed.is_empty() || trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    retry_after_floor(trimmed, date, now_ms)
}

fn retry_after_floor(header: &str, date: Option<&str>, now_ms: u64) -> Option<u64> {
    let received = UNIX_EPOCH.checked_add(Duration::from_millis(now_ms))?;
    match retry_after::read(header, date, received) {
        RetryAfter::Until(until) => {
            let ms = until.duration_since(UNIX_EPOCH).ok()?.as_millis();
            Some(u64::try_from(ms).unwrap_or(u64::MAX))
        }
        RetryAfter::NoWait | RetryAfter::Unparsable => None,
    }
}
