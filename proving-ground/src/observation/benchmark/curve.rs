//! Crawl milestones for the 1,000-page target in ADR 0138.

use std::time::UNIX_EPOCH;

use crate::clock;
use crate::sync::{AtomicU64, Ordering};

pub(super) struct CrawlCurve {
    first_request: AtomicU64,
    origin: tokio::time::Instant,
    documents: AtomicU64,
    start_nanos: AtomicU64,
    end_nanos: AtomicU64,
}

impl Default for CrawlCurve {
    fn default() -> Self {
        Self {
            first_request: AtomicU64::new(0),
            origin: clock::now(),
            documents: AtomicU64::new(0),
            start_nanos: AtomicU64::new(u64::MAX),
            end_nanos: AtomicU64::new(u64::MAX),
        }
    }
}

fn document(method: &str, target: &str) -> bool {
    method == "GET"
        && target.strip_prefix("/sites/1000/").is_some_and(|page| {
            !page.starts_with(['+', '0']) && matches!(page.parse::<u16>(), Ok(1..=1000))
        })
}

impl CrawlCurve {
    /// Only admission crosses a process boundary, so only it needs Unix time.
    pub(super) fn admit(&self, method: &str, target: &str) {
        if self.first_request.load(Ordering::Relaxed) != 0 || !document(method, target) {
            return;
        }
        // An unusable first reading must not be replaced by a later request.
        let micros = clock::wall_now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| u64::try_from(since.as_micros()).ok())
            .filter(|&micros| micros != 0)
            .unwrap_or(u64::MAX);
        let _ =
            self.first_request
                .compare_exchange(0, micros, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Only the two workers reaching the boundaries of the middle 80% read
    /// the monotonic clock. The independent visit digest catches duplicates.
    pub(super) fn completed(&self, method: &str, target: &str) {
        if !document(method, target) {
            return;
        }
        let milestone = match self.documents.fetch_add(1, Ordering::Relaxed) {
            99 => &self.start_nanos,
            899 => &self.end_nanos,
            _ => return,
        };
        if let Some(elapsed) = clock::now().checked_duration_since(self.origin)
            && let Ok(nanos) = u64::try_from(elapsed.as_nanos())
        {
            milestone.store(nanos, Ordering::Relaxed);
        }
    }

    pub(super) fn steady_span_micros(&self) -> Option<u64> {
        let end = self.end_nanos.load(Ordering::Relaxed);
        if end == u64::MAX {
            return None;
        }
        let elapsed = end.checked_sub(self.start_nanos.load(Ordering::Relaxed))?;
        let micros = elapsed / 1_000;
        (micros > 0).then_some(micros)
    }

    pub(super) fn first_request_unix_micros(&self) -> Option<u64> {
        match self.first_request.load(Ordering::Relaxed) {
            0 | u64::MAX => None,
            micros => Some(micros),
        }
    }

    pub(super) fn reset(&self) {
        self.first_request.store(0, Ordering::Relaxed);
        self.documents.store(0, Ordering::Relaxed);
        self.start_nanos.store(u64::MAX, Ordering::Relaxed);
        self.end_nanos.store(u64::MAX, Ordering::Relaxed);
    }
}
