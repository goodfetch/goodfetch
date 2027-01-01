//! Whole-tree memory snapshots and elapsed-time coverage. A baseline can
//! establish a peak, but only a positive-duration interval contributes cost.

use crate::types::{Metric, MissingReason};

#[derive(Clone, Debug, Default)]
pub(super) struct SampledMemory {
    pub(super) samples: u64,
    peak: Option<u64>,
    peak_gap: Option<String>,
    integral: Option<f64>,
    interval_gap: Option<String>,
    elapsed: f64,
    last: Option<u64>,
    denied: bool,
}

impl SampledMemory {
    pub(super) fn record(&mut self, reading: Metric<u64>, seconds: f64) {
        let bytes = reading.copied_value();
        if let Some(bytes) = bytes {
            self.peak = Some(self.peak.map_or(bytes, |peak| peak.max(bytes)));
            self.samples = self.samples.saturating_add(1);
        }
        if !reading.is_measured() {
            let reason = match reading {
                Metric::Partial { reason, .. } => reason,
                Metric::Denied => {
                    self.denied = true;
                    "memory read denied".to_owned()
                }
                _ => "memory sample unavailable".to_owned(),
            };
            self.peak_gap.get_or_insert_with(|| reason.clone());
            if seconds > 0.0 {
                self.interval_gap.get_or_insert(reason);
            }
        }
        if seconds == 0.0 {
            return;
        }
        if !seconds.is_finite() || seconds < 0.0 {
            self.interval_gap = Some("invalid memory sampling interval".to_owned());
            self.last = None;
            return;
        }
        self.elapsed += seconds;
        self.last = bytes;
        if let Some(bytes) = bytes {
            *self.integral.get_or_insert(0.0) += super::accumulate_ram_gb_seconds(bytes, seconds);
        }
    }

    /// There is no live tree left to inspect when a cold child exits
    /// between two ticks. Carry only the last timed read to that exit.
    pub(super) fn include_until_exit(&mut self, wall_seconds: f64) {
        if let (Some(last), Some(integral)) = (self.last, self.integral.as_mut())
            && wall_seconds > self.elapsed
        {
            *integral += super::accumulate_ram_gb_seconds(last, wall_seconds - self.elapsed);
            self.elapsed = wall_seconds;
        }
    }

    pub(super) fn peak(&self) -> Metric<u64> {
        self.tag(self.peak, self.peak_gap.as_deref())
    }

    pub(super) fn ram_gb_seconds(&self, wall_seconds: f64) -> Metric<f64> {
        // Durations come from monotonic timestamps at nanosecond resolution.
        let gap = self.interval_gap.as_deref().or_else(|| {
            (!wall_seconds.is_finite() || (wall_seconds - self.elapsed).abs() > 1e-9)
                .then_some("memory intervals do not cover the trial duration")
        });
        self.tag(self.integral, gap)
    }

    fn tag<T>(&self, value: Option<T>, gap: Option<&str>) -> Metric<T> {
        match (value, gap) {
            (Some(value), Some(reason)) => Metric::partial(value, reason),
            (Some(value), None) => Metric::Measured(value),
            (None, _) if self.denied => Metric::Denied,
            (None, _) => Metric::Missing(MissingReason::NoSamplesCollected {}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_cold_tail_uses_only_the_last_timed_read() {
        let mut memory = SampledMemory::default();
        memory.record(Metric::Measured(2_000_000_000), 0.0);
        memory.include_until_exit(0.5);
        assert!(matches!(memory.ram_gb_seconds(0.5), Metric::Missing(_)));

        memory.record(Metric::Measured(1_000_000_000), 0.5);
        assert!(matches!(
            memory.ram_gb_seconds(1.0),
            Metric::Partial { value: 0.5, .. }
        ));
        memory.include_until_exit(1.0);
        assert_eq!(memory.ram_gb_seconds(1.0), Metric::Measured(1.0));
        assert_eq!(memory.peak(), Metric::Measured(2_000_000_000));
    }

    #[test]
    fn a_failed_final_read_cannot_extend_a_stale_sample_to_exit() {
        let mut memory = SampledMemory::default();
        memory.record(Metric::Measured(1_000_000_000), 0.25);
        memory.record(Metric::Denied, 0.25);
        memory.include_until_exit(1.0);
        assert!(matches!(
            memory.ram_gb_seconds(1.0),
            Metric::Partial { value: 0.25, .. }
        ));
        assert!(matches!(
            memory.peak(),
            Metric::Partial {
                value: 1_000_000_000,
                ..
            }
        ));
    }
}
