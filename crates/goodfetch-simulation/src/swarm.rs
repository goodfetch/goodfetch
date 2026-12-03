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
    Drop,
    JumpWall,
}

impl FaultKind {
    /// Every fault kind supported by the Simulation, in deterministic order.
    pub const ALL: [Self; 7] = [
        Self::Crash,
        Self::Restart,
        Self::Partition,
        Self::Heal,
        Self::Latency,
        Self::Drop,
        Self::JumpWall,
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
            Self::Drop => "Drop",
            Self::JumpWall => "JumpWall",
        };
        f.write_str(name)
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
    /// (Groce et al., ISSTA '12 Swarm Testing) while keeping recovery pairs
    /// coupled (`Partition` iff `Heal`, and `Crash` only with `Restart`).
    /// Calling this twice with the same `seed` always produces the exact same
    /// subset.
    #[must_use]
    pub fn from_seed(seed: u64) -> Self {
        let mut entropy = seeded(seed ^ SWARM_DOMAIN_TAG);
        let mut active_faults = BTreeSet::new();
        if entropy.next_u64() & 1 == 1 {
            active_faults.insert(FaultKind::Partition);
            active_faults.insert(FaultKind::Heal);
        }
        match entropy.next_u64() % 3 {
            0 => {}
            1 => {
                active_faults.insert(FaultKind::Restart);
            }
            _ => {
                active_faults.insert(FaultKind::Crash);
                active_faults.insert(FaultKind::Restart);
            }
        }
        if entropy.next_u64() & 1 == 1 {
            active_faults.insert(FaultKind::Latency);
        }
        if entropy.next_u64() & 1 == 1 {
            active_faults.insert(FaultKind::Drop);
        }
        if entropy.next_u64() & 1 == 1 {
            active_faults.insert(FaultKind::JumpWall);
        }
        if active_faults.is_empty() {
            match entropy.next_u64() % 5 {
                0 => {
                    active_faults.insert(FaultKind::Partition);
                    active_faults.insert(FaultKind::Heal);
                }
                1 => {
                    active_faults.insert(FaultKind::Restart);
                }
                2 => {
                    active_faults.insert(FaultKind::Latency);
                }
                3 => {
                    active_faults.insert(FaultKind::Drop);
                }
                _ => {
                    active_faults.insert(FaultKind::JumpWall);
                }
            }
        }
        Self {
            seed,
            active_faults,
            swarm_enabled: true,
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

    /// Returns whether `kind` is enabled under this configuration.
    #[must_use]
    pub fn allows_kind(&self, kind: FaultKind) -> bool {
        self.active_faults.contains(&kind)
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

    use super::*;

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
        for kind in FaultKind::ALL {
            assert!(
                subsets.iter().any(|set| set.contains(&kind)),
                "expected at least one seed to include {kind}"
            );
            assert!(
                subsets.iter().any(|set| !set.contains(&kind)),
                "expected at least one seed to exclude {kind}"
            );
        }
    }

    #[test]
    fn swarm_testing_couples_recovery_pairs_across_all_seeds() {
        for seed in 1..=256 {
            let cfg = SwarmConfig::from_seed(seed);
            assert!(
                !cfg.active_faults().is_empty(),
                "seed {seed} produced an empty fault subset"
            );
            assert_eq!(
                cfg.allows_kind(FaultKind::Partition),
                cfg.allows_kind(FaultKind::Heal),
                "seed {seed} broke Partition/Heal pairing: {:?}",
                cfg.active_faults()
            );
            assert!(
                !cfg.allows_kind(FaultKind::Crash) || cfg.allows_kind(FaultKind::Restart),
                "seed {seed} enabled Crash without Restart: {:?}",
                cfg.active_faults()
            );
        }
    }

    #[test]
    fn swarm_testing_reproduces_identically_on_replay() {
        for seed in [7_u64, 42, 1337, 999_999] {
            let first = SwarmConfig::from_seed(seed);
            let replay = SwarmConfig::from_seed(seed);
            assert_eq!(first, replay);
            for kind in FaultKind::ALL {
                assert_eq!(first.allows_kind(kind), replay.allows_kind(kind));
            }
        }
    }
}
