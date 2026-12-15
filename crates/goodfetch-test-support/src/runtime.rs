//! What tests and bench targets run on (ADRs 0060 and 0071): a paused
//! current-thread Tokio runtime, one whose blocking pool a test can hold,
//! and proptest's configuration for the running suite on the test's seed.

use std::any::Any;
use std::fmt;
use std::time::Duration;

use proptest::test_runner::{
    Config, FailurePersistence, FileFailurePersistence, PersistedSeed, RngSeed,
};

use crate::variables::{SUITE_VARIABLE, Suite, Variables, current_test};

/// A current-thread Tokio runtime whose clock starts paused, so code that
/// waits takes no real time.
///
/// # Panics
///
/// If Tokio cannot build it, and under `just test` if the test's exercise
/// record cannot be opened.
pub fn runtime() -> tokio::runtime::Runtime {
    started(&mut paused_current_thread())
}

/// A runtime like [`runtime`] whose blocking pool has a single thread, for a
/// test that holds it with [`with_the_blocking_pool_held`].
///
/// # Panics
///
/// If Tokio cannot build it, and under `just test` if the test's exercise
/// record cannot be opened.
pub fn runtime_with_one_blocking_thread() -> tokio::runtime::Runtime {
    started(paused_current_thread().max_blocking_threads(1))
}

/// A current-thread Tokio runtime on real time, as a program's own may be,
/// for a test that drives an SDK the way a program does.
///
/// # Panics
///
/// If Tokio cannot build it, and under `just test` if the test's exercise
/// record cannot be opened.
pub fn real_time_runtime() -> tokio::runtime::Runtime {
    started(goodfetch_runtime::current_thread().enable_all())
}

/// A current-thread runtime's builder, its clock paused.
fn paused_current_thread() -> tokio::runtime::Builder {
    let mut builder = goodfetch_runtime::current_thread();
    builder.enable_all().start_paused(true);
    builder
}

/// The runtime `builder` builds, the process's exercise record subscriber
/// installed first (`trace::install_exercise_subscriber`).
fn started(builder: &mut tokio::runtime::Builder) -> tokio::runtime::Runtime {
    crate::trace::install_exercise_subscriber();
    builder
        .build()
        .unwrap_or_else(|error| panic!("the test runtime cannot start: {error}"))
}

/// Awaits `work` while a job holds a thread of the current runtime's
/// blocking pool, the whole pool on [`runtime_with_one_blocking_thread`],
/// and returns what `work` returned and whether the job still held its
/// thread when `work` ended: `false` when `work` waited for a thread of the
/// pool. The job lets its thread go after 5 seconds of real time in any
/// case, so work that waits for it still ends, even on a paused clock,
/// which does not advance while the job runs.
///
/// # Panics
///
/// If the job cannot run on the pool.
pub async fn with_the_blocking_pool_held<F: Future>(work: F) -> (F::Output, bool) {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (holding, holds) = std::sync::mpsc::channel::<()>();
    #[expect(
        clippy::disallowed_methods,
        reason = "holding the runtime's blocking pool is the job's whole job, and test support reaches no owner's tracker (TESTING.md, Shared helpers)"
    )]
    let job = tokio::runtime::Handle::current().spawn_blocking(move || {
        let _ = holding.send(());
        released.recv_timeout(Duration::from_secs(5)).is_ok()
    });
    holds
        .recv()
        .unwrap_or_else(|error| panic!("the job that holds the blocking pool ended: {error}"));
    let output = work.await;
    let _ = release.send(());
    let held_throughout = job
        .await
        .unwrap_or_else(|error| panic!("the job that holds the blocking pool failed: {error}"));
    (output, held_throughout)
}

/// Holds Tokio's paused current-thread clock still during real I/O (sockets,
/// subprocesses, OS pipes) so paused-clock auto-advance never fires timers
/// early while real I/O is in flight (ADR 0059;
/// `docs/testing/injection-and-determinism.md`).
///
/// The blocking task waits on an explicit release channel with a bounded
/// watchdog timeout so it cannot leak forever even if a guard is forgotten.
/// Prefer [`Self::run`] for a single future or [`Self::finish`] to await
/// blocking-task completion before leaving the test.
pub struct HeldClock {
    release: Option<std::sync::mpsc::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HeldClock {
    /// Maximum wall-clock duration a single hold waits before its watchdog
    /// releases the blocking thread if the guard was leaked without dropping.
    const WATCHDOG: Duration = Duration::from_secs(60);

    /// Acquires a paused-clock hold on the current Tokio runtime and waits
    /// until the blocking task has started running.
    #[must_use]
    pub fn acquire() -> Self {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (holding, holds) = std::sync::mpsc::channel::<()>();
        #[expect(
            clippy::disallowed_methods,
            reason = "holding the paused clock still is the blocking task's whole job (ADR 0059)"
        )]
        let task = tokio::runtime::Handle::current().spawn_blocking(move || {
            let _ = holding.send(());
            let _ = released.recv_timeout(Self::WATCHDOG);
        });
        let _ = holds.recv();
        Self {
            release: Some(release),
            task: Some(task),
        }
    }

    /// Runs `future` while the paused clock is held still, then releases the
    /// hold and awaits the blocking task's completion.
    pub async fn run<F: Future>(future: F) -> F::Output {
        let hold = Self::acquire();
        let output = future.await;
        hold.finish().await;
        output
    }

    /// Releases the hold, awaits the blocking task, advances Tokio's paused
    /// clock by `duration`, and re-acquires the hold for subsequent real I/O.
    pub async fn advance(&mut self, duration: Duration) {
        self.release_and_join().await;
        tokio::time::advance(duration).await;
        *self = Self::acquire();
    }

    /// Releases the hold and awaits the blocking task's completion.
    pub async fn finish(mut self) {
        self.release_and_join().await;
    }

    async fn release_and_join(&mut self) {
        drop(self.release.take());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for HeldClock {
    fn drop(&mut self) {
        drop(self.release.take());
    }
}

/// Minimum `proptest` case count enforced during `T3` rotating-seed exploration
/// (`GOODFETCH_PROPTEST_ROTATING=1`; spec `#4188` / `#4216`).
pub const T3_MIN_PROPTEST_CASES: u32 = 256;

/// Why [`proptest_config_from`] could not build a `proptest` configuration.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProptestConfigError {
    /// `GOODFETCH_TEST_SEED` was invalid.
    #[error(transparent)]
    Seed(#[from] crate::variables::SeedError),
    /// `GOODFETCH_TEST_SUITE` was invalid.
    #[error(transparent)]
    Suite(#[from] crate::variables::SuiteError),
    /// `PROPTEST_CASES` was invalid during `T3` rotating exploration.
    #[error(transparent)]
    Cases(#[from] crate::variables::ProptestCasesError),
}

/// Proptest's configuration for the running test: [`proptest_config_for`]
/// its suite and seed in `T1`/`T2`, or extended rotating-seed `>= 256` cases
/// in `T3` when `GOODFETCH_PROPTEST_ROTATING=1` is set (`#4216`).
///
/// # Panics
///
/// If `GOODFETCH_TEST_SEED`, `GOODFETCH_TEST_SUITE`, or (in `T3` rotating
/// mode) `PROPTEST_CASES` cannot be read.
pub fn proptest_config() -> Config {
    let variables = Variables::from_process();
    proptest_config_from(&variables, &current_test())
        .unwrap_or_else(|error| panic!("proptest's configuration cannot be read: {error}"))
}

/// Replays committed `proptest-regressions` files without mutating or creating
/// files in the source tree during automated suite/gate runs.
#[derive(Clone, Debug, Default, PartialEq)]
struct ReadOnlyFilePersistence(FileFailurePersistence);

impl FailurePersistence for ReadOnlyFilePersistence {
    fn load_persisted_failures2(&self, source_file: Option<&'static str>) -> Vec<PersistedSeed> {
        self.0.load_persisted_failures2(source_file)
    }

    fn save_persisted_failure2(
        &mut self,
        _source_file: Option<&'static str>,
        _seed: PersistedSeed,
        _shrunken_value: &dyn fmt::Debug,
    ) {
        // Intentional no-op: automated suite runs must not dirty tracked
        // `proptest-regressions` files in the checkout.
    }

    fn box_clone(&self) -> Box<dyn FailurePersistence> {
        Box::new(self.clone())
    }

    fn eq(&self, other: &dyn FailurePersistence) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|rhs| self == rhs)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Builds a proptest [`Config`] from `variables` for `test`.
///
/// In `T1`/`T2` (`GOODFETCH_PROPTEST_ROTATING` unset or not `1`), uses the
/// deterministic fixed seed and suite case count (`16` in Quick, `256` in
/// Pre-merge/Release) and ignores `PROPTEST_CASES`. In `T3` rotating mode
/// (`GOODFETCH_PROPTEST_ROTATING=1`), mixes the rotating seed with `test` so
/// distinct tests explore distinct streams and enforces `cases >= 256`.
/// Whenever `GOODFETCH_TEST_SUITE` is set (any `just test` / gate run),
/// failure persistence stays read-only so committed regression files are
/// replayed without dirtying the working tree.
///
/// # Errors
///
/// Returns [`ProptestConfigError`] if any required variable is malformed.
pub fn proptest_config_from(
    variables: &Variables,
    test: &str,
) -> Result<Config, ProptestConfigError> {
    let suite = variables.suite()?;
    let failure_persistence = if variables.get(SUITE_VARIABLE).is_some() {
        Some(Box::new(ReadOnlyFilePersistence::default()) as Box<dyn FailurePersistence>)
    } else {
        Config::default().failure_persistence
    };
    if variables.proptest_rotating() {
        let seed = variables.rotating_seed(test)?;
        let requested_cases = variables.proptest_cases()?;
        let cases = requested_cases
            .unwrap_or(T3_MIN_PROPTEST_CASES)
            .max(T3_MIN_PROPTEST_CASES);
        return Ok(Config {
            cases,
            rng_seed: RngSeed::Fixed(seed),
            failure_persistence,
            ..Config::default()
        });
    }
    let seed = variables.seed(test)?;
    Ok(Config {
        failure_persistence,
        ..proptest_config_for(suite, seed)
    })
}

/// 16 cases in the Quick suite and 256 above it, on this fixed seed (`T1`/`T2`).
/// A test that needs another count sets it itself.
pub fn proptest_config_for(suite: Suite, seed: u64) -> Config {
    let cases = match suite {
        Suite::Quick => 16,
        Suite::PreMerge | Suite::Release => 256,
    };
    Config {
        cases,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    }
}

#[cfg(test)]
mod tests;
