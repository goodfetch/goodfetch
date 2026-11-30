//! The Simulation: turmoil's world, built from one seed, whose hosts boot
//! with a paused Clock, their own Entropy and a task owner whose blocking
//! work runs inline.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::{Clock, WallClockControl};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};

use crate::network::{DropRegistry, SharedDrops, with_active_drops};
use crate::seeds::{SeedStreams, seeded};
use crate::swarm::{FaultKind, SwarmConfig};

/// A run of hosts on turmoil's network, from one seed.
pub struct Simulation {
    world: turmoil::Sim<'static>,
    start: SystemTime,
    seeds: SeedStreams,
    swarm: SwarmConfig,
    wall_clocks: BTreeMap<String, Rc<WallClockControl>>,
    drops: SharedDrops,
}

impl Simulation {
    /// A Simulation of `seed`, whose wall time starts at `start`, with every
    /// fault kind enabled (`T1`/`T2` fixed-seed default).
    pub fn new(seed: u64, start: SystemTime) -> Self {
        Self::with_swarm(seed, start, SwarmConfig::all(seed))
    }

    /// A Simulation of `seed` with `T3` Swarm Testing explicitly enabled
    /// (deterministic random fault-subset selection from `seed`).
    pub fn new_swarm(seed: u64, start: SystemTime) -> Self {
        Self::with_swarm(seed, start, SwarmConfig::from_seed(seed))
    }

    /// A Simulation of `seed` with an explicit [`SwarmConfig`].
    pub fn with_swarm(seed: u64, start: SystemTime, swarm: SwarmConfig) -> Self {
        let seeds = SeedStreams::derive(seed);
        let world = turmoil::Builder::new()
            .rng_seed(seeds.turmoil)
            .epoch(start)
            .build();
        #[expect(
            clippy::disallowed_types,
            reason = "single-threaded simulation transport drop registry shared with Send copy tasks (ADR 0060)"
        )]
        let drops = Arc::new(std::sync::Mutex::new(DropRegistry::default()));
        Self {
            world,
            start,
            seeds,
            swarm,
            wall_clocks: BTreeMap::new(),
            drops,
        }
    }

    fn wall_control(&mut self, name: &str) -> Rc<WallClockControl> {
        Rc::clone(self.wall_clocks.entry(name.to_owned()).or_insert_with(|| {
            #[expect(
                clippy::disallowed_methods,
                reason = "the Simulation is a test harness controlling host wall clocks (ADR 0060)"
            )]
            Rc::new(WallClockControl::new())
        }))
    }

    /// Total outbound packets dropped at the `transport` seam during this
    /// Simulation run.
    #[must_use]
    pub fn dropped_packets(&self) -> u64 {
        self.drops
            .lock()
            .expect("invariant: simulation drop registry lock is never poisoned")
            .dropped()
    }

    /// Cumulative wall-clock jump offset in milliseconds currently applied to
    /// `host`, if that host was registered with this Simulation.
    #[must_use]
    pub fn wall_offset_millis(&self, host: &str) -> Option<i64> {
        self.wall_clocks
            .get(host)
            .map(|control| control.offset_millis())
    }

    /// Active Swarm fault-subset configuration for this run.
    #[must_use]
    pub const fn swarm_config(&self) -> &SwarmConfig {
        &self.swarm
    }

    /// The seed of the Fault plan generator's stream of the Simulation of
    /// `seed`: proptest generates that Simulation's plans from it.
    pub fn fault_plan_seed(seed: u64) -> u64 {
        SeedStreams::derive(seed).fault_plan
    }

    /// Declares the host `name`, which `boot` runs, and runs again each
    /// time a restart brings it back: each boot reads wall time from where
    /// the Simulation is, and draws from the next seed of the host's
    /// stream.
    pub fn host<F, Fut>(&mut self, name: &str, boot: F)
    where
        F: Fn(Host) -> Fut + 'static,
        Fut: Future<Output = turmoil::Result> + 'static,
    {
        let start = self.start;
        let stream = Rc::new(RefCell::new(self.seeds.host()));
        let wall_control = self.wall_control(name);
        let boot = Rc::new(boot);
        self.world.host(name, move || {
            let (stream, wall_control, boot) = (
                Rc::clone(&stream),
                Rc::clone(&wall_control),
                Rc::clone(&boot),
            );
            async move {
                let entropy = seeded(stream.borrow_mut().next_u64());
                boot(Host::booted(start, entropy, &wall_control)).await
            }
        });
    }

    /// Declares the client `name`, which runs `run` once; the Simulation
    /// runs until every client is done.
    pub fn client<F, Fut>(&mut self, name: &str, run: F)
    where
        F: FnOnce(Host) -> Fut + 'static,
        Fut: Future<Output = turmoil::Result> + 'static,
    {
        let start = self.start;
        let mut stream = self.seeds.host();
        let wall_control = self.wall_control(name);
        self.world.client(name, async move {
            let entropy = seeded(stream.next_u64());
            run(Host::booted(start, entropy, &wall_control)).await
        });
    }

    /// turmoil's world, for what [`Fault`] does not name.
    pub fn world(&mut self) -> &mut turmoil::Sim<'static> {
        &mut self.world
    }

    /// How far the Simulation's time has moved.
    pub fn elapsed(&self) -> Duration {
        self.world.elapsed()
    }

    /// Injects `fault` into the host `host`, now.
    ///
    /// # Panics
    ///
    /// When `host` names no host, or names a client, which turmoil neither
    /// crashes nor restarts.
    pub fn inject(&mut self, host: &str, fault: &Fault) {
        match fault {
            Fault::Crash => self.world.crash(host),
            Fault::Restart => self.world.bounce(host),
            Fault::Partition { peer } => self.world.partition(host, peer.as_str()),
            Fault::Heal { peer } => self.world.repair(host, peer.as_str()),
            Fault::Latency { peer, delay } => {
                self.world.set_link_latency(host, peer.as_str(), *delay);
            }
            Fault::Drop { peer } => {
                let from = self.world.lookup(host);
                let to = self.world.lookup(peer.as_str());
                self.drops
                    .lock()
                    .expect("invariant: simulation drop registry lock is never poisoned")
                    .schedule_drop(from, to);
            }
            Fault::JumpWall { delta_millis } => {
                let control = self.wall_clocks.get(host).unwrap_or_else(|| {
                    panic!("cannot inject JumpWall into unknown Simulation host `{host}`")
                });
                control.jump_wall(*delta_millis);
            }
        }
    }

    /// Runs until every client is done, injecting each fault once the
    /// Simulation's time reaches its moment, those of one moment in their
    /// order; a fault whose moment the run does not reach is not injected.
    ///
    /// # Errors
    ///
    /// As [`Simulation::run`].
    ///
    /// # Panics
    ///
    /// As [`Simulation::inject`].
    pub fn run_injecting(
        &mut self,
        injections: impl IntoIterator<Item = Injection>,
    ) -> turmoil::Result {
        let mut injections: Vec<Injection> = injections
            .into_iter()
            .filter(|injection| self.swarm.allows_kind(injection.fault.kind()))
            .collect();
        // A stable sort: one moment's faults keep their order.
        injections.sort_by_key(|injection| injection.at);
        let mut pending = injections.into_iter().peekable();
        loop {
            while let Some(injection) = pending.next_if(|next| next.at <= self.elapsed()) {
                self.inject(&injection.host, &injection.fault);
            }
            match self.step() {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) if self.swarm.is_swarm_enabled() => {
                    return Err(format!("{}\ncause: {error}", self.swarm.failure_banner()).into());
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Moves every host one tick on; whether every client is done.
    ///
    /// # Errors
    ///
    /// The first host's failure.
    pub fn step(&mut self) -> turmoil::Result<bool> {
        let drops = Arc::clone(&self.drops);
        with_active_drops(&drops, || self.world.step())
    }

    /// Runs until every client is done.
    ///
    /// # Errors
    ///
    /// The first host's failure, or turmoil's when the run outlasts its
    /// duration.
    pub fn run(&mut self) -> turmoil::Result {
        let drops = Arc::clone(&self.drops);
        match with_active_drops(&drops, || self.world.run()) {
            Ok(()) => Ok(()),
            Err(error) if self.swarm.is_swarm_enabled() => {
                Err(format!("{}\ncause: {error}", self.swarm.failure_banner()).into())
            }
            Err(error) => Err(error),
        }
    }
}

/// A fault the Simulation injects into a host: process crashes/restarts,
/// turmoil link partitions/heals/latency, deterministic outbound packet
/// drops at the `transport` seam ([`Fault::Drop`]), and forward/backward
/// wall-clock perturbations at the `Clock` seam ([`Fault::JumpWall`], ADR 0060).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The host's process crashes: its tasks stop, and the connections it
    /// held carry nothing more.
    Crash,
    /// The host's process starts again, as a new boot; a running one
    /// crashes first.
    Restart,
    /// The link between the host and `peer` loses each message sent on it.
    Partition {
        /// The host on the link's other end.
        peer: String,
    },
    /// The link between the host and `peer` carries messages again.
    Heal {
        /// The host on the link's other end.
        peer: String,
    },
    /// The link between the host and `peer` delays each message by
    /// `delay`.
    Latency {
        /// The host on the link's other end.
        peer: String,
        /// The delay.
        delay: Duration,
    },
    /// Drops the next outbound packet/chunk sent from the host to `peer` at
    /// `goodfetch-simulation`'s `transport` adapter seam.
    Drop {
        /// The host on the link's other end.
        peer: String,
    },
    /// Perturbs the host's wall clock by `delta_millis` milliseconds
    /// (positive jumps forward, negative jumps backward) at the `Clock` seam
    /// while leaving its monotonic clock untouched.
    JumpWall {
        /// Signed millisecond delta applied to the host's wall clock.
        delta_millis: i64,
    },
}

/// A fault to inject into a host at a moment of the Simulation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Injection {
    /// The moment, from the Simulation's start.
    pub at: Duration,
    /// The host.
    pub host: String,
    /// The fault.
    pub fault: Fault,
}

/// What a host's boot runs with.
pub struct Host {
    clock: Clock,
    entropy: Entropy,
    owner: TaskOwner,
}

impl Host {
    /// Called on the host's runtime, where its paused Clock starts.
    fn booted(start: SystemTime, entropy: Entropy, wall_control: &WallClockControl) -> Self {
        let since = turmoil::sim_elapsed().unwrap_or_default();
        #[expect(
            clippy::disallowed_methods,
            reason = "the Simulation is a test harness, whose hosts run on paused time (ADR 0060)"
        )]
        let clock = Clock::paused_with_jump(start + since, wall_control);
        Self {
            clock,
            entropy,
            owner: TaskOwner::root_on_cores(BlockingPolicy::Inline, NonZeroUsize::MIN),
        }
    }

    /// Its Clock, which reads the Simulation's time.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Its Entropy, drawn from this boot's seed.
    pub fn entropy(&mut self) -> &mut Entropy {
        &mut self.entropy
    }

    /// The owner of its tasks.
    pub fn owner(&self) -> &TaskOwner {
        &self.owner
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
            Self::Drop { .. } => FaultKind::Drop,
            Self::JumpWall { .. } => FaultKind::JumpWall,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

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
