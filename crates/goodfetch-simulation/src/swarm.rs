//! Rotating-seed Swarm Testing for the Simulation (`turmoil` DST; Groce et al.,
//! ISSTA '12; ADR 0060, spec `#4188` / `#4216`).
//!
//! In `T1` and `T2`, simulations run with fixed seeds and every fault kind
//! enabled ([`SwarmConfig::all`]). In `T3` (`GOODFETCH_SWARM_T3=1`), each
//! rotating seed deterministically derives a non-empty subset of [`FaultKind`]
//! so fault interactions do not mask one another; any failure prints the exact
//! seed and active fault configuration for identical replay.

use std::collections::BTreeSet;
use std::fmt;

use crate::harness::{Fault, Injection};
use crate::seeds::seeded;

/// Domain separation constant combined with the Simulation seed before deriving
/// the Swarm fault-subset stream so existing `turmoil`, `fault_plan`, and host
/// seed streams stay unchanged.
const SWARM_DOMAIN_TAG: u64 = 0x5741_524D_5433_0001;

/// Environment variable activating `T3` Swarm Testing mode (`=1`).
pub const SWARM_T3_VARIABLE: &str = "GOODFETCH_SWARM_T3";

/// Class of fault that [`SwarmConfig`] can include or exclude for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FaultKind {
    Crash,
    Restart,
    Partition,
    Heal,
    Latency,
}

impl FaultKind {
    /// Every fault kind supported by [`Fault`], in deterministic order.
    pub const ALL: [Self; 5] = [
        Self::Crash,
        Self::Restart,
        Self::Partition,
        Self::Heal,
        Self::Latency,
    ];
}

impl fmt::Display for FaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Crash => "Crash",
            Self::Restart => "Restart",
            Self::Partition => "Partition",
            Self::Heal => "Heal",
            Self::Latency => "Latency",
        };
        f.write_str(name)
    }
}

impl Fault {
    /// Classifies this fault into its [`FaultKind`].
    #[must_use]
    pub const fn kind(&self) -> FaultKind {
        match self {
            Self::Crash => FaultKind::Crash,
            Self::Restart => FaultKind::Restart,
            Self::Partition { .. } => FaultKind::Partition,
            Self::Heal { .. } => FaultKind::Heal,
            Self::Latency { .. } => FaultKind::Latency,
        }
    }
}

/// Deterministic fault-subset configuration for one Simulation run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmConfig {
    seed: u64,
    active_faults: BTreeSet<FaultKind>,
    swarm_enabled: bool,
}

impl SwarmConfig {
    /// Enables every [`FaultKind`] (the fixed `T1`/`T2` default).
    #[must_use]
    pub fn all(seed: u64) -> Self {
        Self {
            seed,
            active_faults: FaultKind::ALL.into_iter().collect(),
            swarm_enabled: false,
        }
    }

    /// Deterministically derives a non-empty [`FaultKind`] subset from `seed`
    /// (Groce et al., ISSTA '12 Swarm Testing). Calling this twice with the
    /// same `seed` always produces the exact same subset.
    #[must_use]
    pub fn from_seed(seed: u64) -> Self {
        let mut entropy = seeded(seed ^ SWARM_DOMAIN_TAG);
        let mut active_faults = BTreeSet::new();
        for kind in FaultKind::ALL {
            if entropy.next_u64() & 1 == 1 {
                active_faults.insert(kind);
            }
        }
        if active_faults.is_empty() {
            let pick = usize::try_from(entropy.next_u64() % (FaultKind::ALL.len() as u64))
                .expect("invariant: remainder fits in FaultKind::ALL.len()");
            active_faults.insert(FaultKind::ALL[pick]);
        }
        Self {
            seed,
            active_faults,
            swarm_enabled: true,
        }
    }

    /// Reads `GOODFETCH_SWARM_T3`: when set to `1`, activates Swarm Testing
    /// for `seed`; otherwise keeps all fault kinds active (`T1`/`T2` default).
    #[must_use]
    pub fn from_env(seed: u64) -> Self {
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness reads its own T3 swarm toggle (ADR 0060)"
        )]
        let enabled = std::env::var(SWARM_T3_VARIABLE).is_ok_and(|value| value.trim() == "1");
        if enabled {
            Self::from_seed(seed)
        } else {
            Self::all(seed)
        }
    }

    /// The seed this configuration was derived from.
    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// Whether Swarm fault-subset selection is active.
    #[must_use]
    pub const fn is_swarm_enabled(&self) -> bool {
        self.swarm_enabled
    }

    /// Active fault kinds permitted during this run.
    #[must_use]
    pub const fn active_faults(&self) -> &BTreeSet<FaultKind> {
        &self.active_faults
    }

    /// Returns whether `fault` is enabled under this configuration.
    #[must_use]
    pub fn allows(&self, fault: &Fault) -> bool {
        self.active_faults.contains(&fault.kind())
    }

    /// Filters a sequence of [`Injection`]s to those enabled by this Swarm
    /// configuration, preserving relative order.
    #[must_use]
    pub fn filter_injections(
        &self,
        injections: impl IntoIterator<Item = Injection>,
    ) -> Vec<Injection> {
        injections
            .into_iter()
            .filter(|injection| self.allows(&injection.fault))
            .collect()
    }

    /// Formats the failure diagnostic banner naming the exact seed, active
    /// fault configuration, and replay command.
    #[must_use]
    pub fn failure_banner(&self) -> String {
        let faults: Vec<String> = self.active_faults.iter().map(ToString::to_string).collect();
        let mode = if self.swarm_enabled {
            "GOODFETCH_SWARM_T3=1 "
        } else {
            ""
        };
        format!(
            "Simulation failure: seed={} active_faults=[{}] (replay: {mode}GOODFETCH_TEST_SEED={} GOODFETCH_TEST_SUITE=pre-merge just simulate <scenario>)",
            self.seed,
            faults.join(", "),
            self.seed
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::harness::Simulation;

    #[test]
    fn swarm_testing_derives_distinct_fault_subsets_from_distinct_seeds() {
        let mut subsets: BTreeSet<Vec<FaultKind>> = BTreeSet::new();
        for seed in 1..=64 {
            let cfg = SwarmConfig::from_seed(seed);
            assert!(cfg.is_swarm_enabled());
            assert!(
                !cfg.active_faults().is_empty(),
                "seed {seed} produced an empty fault subset"
            );
            subsets.insert(cfg.active_faults().iter().copied().collect());
        }
        assert!(
            subsets.len() >= 8,
            "expected Swarm Testing to explore diverse fault subsets across 64 seeds, got only {}",
            subsets.len()
        );
        assert!(
            subsets.iter().any(|set| set.len() < FaultKind::ALL.len()),
            "expected at least one seed to disable some fault kinds"
        );
    }

    #[test]
    fn swarm_testing_reproduces_identically_on_replay() {
        let plan = vec![
            Injection {
                at: Duration::from_millis(10),
                host: "node-a".to_owned(),
                fault: Fault::Crash,
            },
            Injection {
                at: Duration::from_millis(20),
                host: "node-a".to_owned(),
                fault: Fault::Restart,
            },
            Injection {
                at: Duration::from_millis(30),
                host: "node-a".to_owned(),
                fault: Fault::Partition {
                    peer: "node-b".to_owned(),
                },
            },
            Injection {
                at: Duration::from_millis(40),
                host: "node-a".to_owned(),
                fault: Fault::Heal {
                    peer: "node-b".to_owned(),
                },
            },
            Injection {
                at: Duration::from_millis(50),
                host: "node-a".to_owned(),
                fault: Fault::Latency {
                    peer: "node-b".to_owned(),
                    delay: Duration::from_millis(25),
                },
            },
        ];

        for seed in [7_u64, 42, 1337, 999_999] {
            let first = SwarmConfig::from_seed(seed);
            let replay = SwarmConfig::from_seed(seed);
            assert_eq!(first, replay);
            assert_eq!(
                first.filter_injections(plan.clone()),
                replay.filter_injections(plan.clone())
            );
        }
    }

    #[test]
    fn swarm_simulation_failure_reports_seed_and_active_fault_configuration() {
        let seed = 4242;
        let mut sim = Simulation::new_swarm(seed, SystemTime::UNIX_EPOCH);
        let expected_banner = sim.swarm_config().failure_banner();
        assert!(expected_banner.contains("seed=4242"), "{expected_banner}");
        assert!(
            expected_banner.contains("GOODFETCH_SWARM_T3=1"),
            "{expected_banner}"
        );
        for fault in sim.swarm_config().active_faults() {
            assert!(
                expected_banner.contains(&fault.to_string()),
                "missing {fault} in {expected_banner}"
            );
        }

        sim.client("failing-client", |_host| async {
            Err("planted invariant breach".into())
        });
        let err = sim
            .run_injecting(Vec::new())
            .expect_err("client failure must bubble up");
        let rendered = err.to_string();
        assert!(rendered.contains("seed=4242"), "{rendered}");
        assert!(rendered.contains("active_faults=["), "{rendered}");
        assert!(rendered.contains("planted invariant breach"), "{rendered}");
    }
}
