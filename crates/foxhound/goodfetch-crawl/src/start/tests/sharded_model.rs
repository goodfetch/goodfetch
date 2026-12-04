//! Deterministic parallel shard runner for [`StateMachineTest`] suites.
//!
//! Partitions runs with `config.cases >= 16` into a fixed number of logical
//! shards so every host explores identical `(seed, case_count)` streams
//! regardless of core count, executing those shards across up to
//! `available_parallelism().min(SHARDS)` worker threads while preserving
//! `PROPTEST_*` environment overrides, single-replay regression loading on
//! shard 0, and serialized failure persistence across all shards.

#![expect(
    clippy::disallowed_types,
    reason = "test-only shard runner coordinating OS worker threads outside loom"
)]

use std::any::Any;
use std::fmt;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use goodfetch_test_support::PROPTEST_ROTATING_VARIABLE;
use proptest::test_runner::{
    Config, FailurePersistence, PersistedSeed, RngSeed, TestRunner, contextualize_config,
};
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};

/// Fixed logical shard count for runs with `config.cases >= 16`.
const SHARDS: usize = 6;

/// Shares one [`FailurePersistence`] across parallel shards: shard 0 replays
/// existing regressions and saves new failures; shards `1..SHARDS` skip
/// replaying existing regressions and serialize any newly discovered failure
/// save through the shared mutex.
#[derive(Clone, Debug)]
struct SharedPersistence {
    inner: Arc<Mutex<Box<dyn FailurePersistence>>>,
    replay_existing: bool,
}

impl SharedPersistence {
    fn new(inner: Arc<Mutex<Box<dyn FailurePersistence>>>, replay_existing: bool) -> Self {
        Self {
            inner,
            replay_existing,
        }
    }
}

impl FailurePersistence for SharedPersistence {
    fn load_persisted_failures2(&self, source_file: Option<&'static str>) -> Vec<PersistedSeed> {
        if self.replay_existing {
            self.inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .load_persisted_failures2(source_file)
        } else {
            Vec::new()
        }
    }

    fn save_persisted_failure2(
        &mut self,
        source_file: Option<&'static str>,
        seed: PersistedSeed,
        shrunken_value: &dyn fmt::Debug,
    ) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .save_persisted_failure2(source_file, seed, shrunken_value);
    }

    fn box_clone(&self) -> Box<dyn FailurePersistence> {
        Box::new(self.clone())
    }

    fn eq(&self, other: &dyn FailurePersistence) -> bool {
        other.as_any().downcast_ref::<Self>().is_some_and(|rhs| {
            Arc::ptr_eq(&self.inner, &rhs.inner) && self.replay_existing == rhs.replay_existing
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Runs a [`StateMachineTest`] across deterministic parallel shards when
/// `config.cases >= 16`, preserving exact total case count, `PROPTEST_*`
/// overrides, persisted regression replay (on shard 0), deterministic seeding,
/// and full shrinking.
pub(super) fn run_state_machine_sharded<T>(
    config: Config,
    source_file: &'static str,
    test_name: &'static str,
    transitions: Range<usize>,
) where
    T: StateMachineTest + 'static,
    <T::Reference as ReferenceStateMachine>::State: 'static,
    <T::Reference as ReferenceStateMachine>::Transition: 'static,
{
    let rotating_floor = (std::env::var(PROPTEST_ROTATING_VARIABLE).ok().as_deref() == Some("1"))
        .then_some(config.cases);
    let mut config = contextualize_config(config);
    if let Some(floor) = rotating_floor {
        config.cases = config.cases.max(floor);
    }
    config.source_file = Some(source_file);
    config.test_name = Some(test_name);

    let shards = if config.cases >= 16 {
        SHARDS.min(usize::try_from(config.cases).unwrap_or(SHARDS))
    } else {
        1
    };

    if shards <= 1 {
        run_shard::<T>(&config, transitions, 0);
        return;
    }

    let count = u32::try_from(shards).expect("invariant: SHARDS fits in u32");
    let base = config.cases / count;
    let rem = config.cases % count;
    let rng_seed = config.rng_seed;
    let shared_persistence = config
        .failure_persistence
        .take()
        .map(|persistence| Arc::new(Mutex::new(persistence)));

    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(shards);
    let parent_name = std::thread::current()
        .name()
        .unwrap_or(test_name)
        .to_owned();
    let next_shard = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);

    let run_worker = |base_config: Config| {
        loop {
            if failed.load(Ordering::Relaxed) {
                break;
            }
            let index = next_shard.fetch_add(1, Ordering::Relaxed);
            if index >= shards {
                break;
            }
            let ordinal = u32::try_from(index).expect("invariant: shard index fits in u32");
            let failure_persistence = shared_persistence.as_ref().map(|inner| {
                Box::new(SharedPersistence::new(Arc::clone(inner), index == 0))
                    as Box<dyn FailurePersistence>
            });
            let shard_config = Config {
                cases: base + u32::from(ordinal < rem),
                rng_seed: derive_shard_seed(rng_seed, u64::from(ordinal)),
                failure_persistence,
                ..base_config.clone()
            };
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                run_shard::<T>(&shard_config, transitions.clone(), index);
            })) {
                failed.store(true, Ordering::Relaxed);
                resume_unwind(payload);
            }
        }
    };

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers.saturating_sub(1));
        for worker in 1..workers {
            let worker_base = config.clone();
            let run_worker = &run_worker;
            let handle = std::thread::Builder::new()
                .name(format!("{parent_name}#worker-{worker}"))
                .spawn_scoped(scope, move || run_worker(worker_base))
                .expect("invariant: state machine test shard worker spawns");
            handles.push(handle);
        }

        let mut first_failure = catch_unwind(AssertUnwindSafe(|| run_worker(config))).err();
        for handle in handles {
            if let Err(payload) = handle.join()
                && first_failure.is_none()
            {
                first_failure = Some(payload);
            }
        }
        if let Some(payload) = first_failure {
            resume_unwind(payload);
        }
    });
}

fn derive_shard_seed(seed: RngSeed, shard: u64) -> RngSeed {
    if shard == 0 {
        return seed;
    }
    let mix = shard.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    match seed {
        RngSeed::Fixed(base) => RngSeed::Fixed(base.wrapping_add(mix)),
        RngSeed::Random => RngSeed::Random,
    }
}

fn run_shard<T>(config: &Config, transitions: Range<usize>, shard: usize)
where
    T: StateMachineTest,
{
    let strategy =
        <<T as StateMachineTest>::Reference as ReferenceStateMachine>::sequential_strategy(
            transitions,
        );
    let mut runner = TestRunner::new(config.clone());
    runner
        .run(&strategy, |(initial_state, seq, seen_counter)| {
            T::test_sequential(config.clone(), initial_state, seq, seen_counter);
            Ok(())
        })
        .unwrap_or_else(|error| {
            panic!(
                "state machine shard {shard} (seed {:?}) failed: {error}\n{runner}",
                config.rng_seed
            )
        });
}
