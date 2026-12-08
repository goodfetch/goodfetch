//! Per-trial verdict correlation (`?trial=<id>`) backed by a bounded LRU
//! store (#4601): isolates concurrent trials and stray internet traffic so
//! one request can never clobber another trial's verdict or exhaust memory.

use std::collections::{BTreeMap, HashMap};

use super::{Vendor, Verdict};

/// Maximum number of `(Vendor, TrialId)` verdicts retained concurrently.
pub(super) const CAPACITY: usize = 1_024;

/// Maximum length in bytes of a valid `trial` query identifier.
const MAX_TRIAL_LEN: usize = 128;

/// Validates a `trial` identifier: 1–128 ASCII characters from `[A-Za-z0-9._-]`.
pub(super) fn is_valid(id: &str) -> bool {
    (1..=MAX_TRIAL_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Extracts and validates an optional `trial` query parameter from `query`.
///
/// Returns `Ok(None)` when absent, `Ok(Some(id))` when present once and valid,
/// or `Err(())` when malformed or duplicated.
pub(super) fn parse_query(query: &str) -> Result<Option<String>, ()> {
    let mut found: Option<String> = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key != "trial" {
            continue;
        }
        if found.is_some() || !is_valid(&value) {
            return Err(());
        }
        found = Some(value.into_owned());
    }
    Ok(found)
}

/// Bounded LRU store mapping `(Vendor, TrialId)` to its latest [`Verdict`].
pub(super) struct TrialVerdicts {
    capacity: usize,
    next_tick: u64,
    entries: HashMap<(Vendor, String), (u64, Verdict)>,
    order: BTreeMap<u64, (Vendor, String)>,
}

impl TrialVerdicts {
    pub(super) fn new() -> Self {
        Self::with_capacity(CAPACITY)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            next_tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    /// Inserts or replaces the verdict for `(vendor, trial)`, evicting the
    /// least-recently-used entry if the store is at capacity.
    pub(super) fn insert(&mut self, vendor: Vendor, trial: String, verdict: Verdict) {
        if self.capacity == 0 {
            return;
        }
        let key = (vendor, trial);
        let tick = self.next_tick;
        self.next_tick += 1;
        if let Some((old_tick, slot)) = self.entries.get_mut(&key) {
            self.order.remove(old_tick);
            *old_tick = tick;
            *slot = verdict;
            self.order.insert(tick, key);
            return;
        }
        if self.entries.len() >= self.capacity
            && let Some((_, oldest)) = self.order.pop_first()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(key.clone(), (tick, verdict));
        self.order.insert(tick, key);
    }

    /// Looks up the verdict for `(vendor, trial)`, promoting its recency.
    pub(super) fn get(&mut self, vendor: Vendor, trial: &str) -> Option<Verdict> {
        let key = (vendor, trial.to_owned());
        let (old_tick, verdict) = self.entries.get_mut(&key)?;
        let tick = self.next_tick;
        self.next_tick += 1;
        self.order.remove(old_tick);
        *old_tick = tick;
        let cloned = verdict.clone();
        self.order.insert(tick, key);
        Some(cloned)
    }

    /// Drops every stored trial verdict.
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.next_tick = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::Outcome;

    fn sample(vendor: Vendor, trial: &str, outcome: Outcome) -> Verdict {
        Verdict {
            vendor,
            outcome,
            classification: None,
            labels: Vec::new(),
            score: None,
            reason: None,
            trial: Some(trial.to_owned()),
        }
    }

    #[test]
    fn validates_trial_identifiers() {
        assert!(is_valid("A"));
        assert!(is_valid("trial-1_2.3"));
        assert!(is_valid(&"x".repeat(128)));
        assert!(!is_valid(""));
        assert!(!is_valid(&"x".repeat(129)));
        assert!(!is_valid("a/b"));
        assert!(!is_valid("a b"));
        assert!(!is_valid("a?b"));
        assert!(!is_valid("é"));
    }

    #[test]
    fn parses_query_strings() {
        assert_eq!(parse_query(""), Ok(None));
        assert_eq!(parse_query("foo=bar"), Ok(None));
        assert_eq!(
            parse_query("foo=bar&trial=trial_1.2-a"),
            Ok(Some("trial_1.2-a".to_owned()))
        );
        assert_eq!(parse_query("trial="), Err(()));
        assert_eq!(parse_query("trial=a&trial=b"), Err(()));
        assert_eq!(parse_query("trial=bad%20id"), Err(()));
    }

    #[test]
    fn lru_evicts_least_recently_used_and_clears() {
        let mut store = TrialVerdicts::with_capacity(2);
        store.insert(
            Vendor::Altcha,
            "a".to_owned(),
            sample(Vendor::Altcha, "a", Outcome::Passed),
        );
        store.insert(
            Vendor::Altcha,
            "b".to_owned(),
            sample(Vendor::Altcha, "b", Outcome::Failed),
        );
        // Touch "a" so "b" is now the LRU entry.
        assert_eq!(
            store.get(Vendor::Altcha, "a").map(|v| v.outcome),
            Some(Outcome::Passed)
        );
        store.insert(
            Vendor::Altcha,
            "c".to_owned(),
            sample(Vendor::Altcha, "c", Outcome::Inconclusive),
        );
        assert!(store.get(Vendor::Altcha, "b").is_none());
        assert!(store.get(Vendor::Altcha, "a").is_some());
        assert!(store.get(Vendor::Altcha, "c").is_some());

        store.clear();
        assert!(store.get(Vendor::Altcha, "a").is_none());
        assert!(store.get(Vendor::Altcha, "c").is_none());
    }
}
