//! Registry and dispatcher for all Layer 1 targetable atomic microbenchmark
//! families and synthetic sync-vs-async calibration fixtures (spec #4142).

pub mod browser_cdp;
pub mod frontier;
pub mod http_fetch;
pub mod ipc_runtime;
pub mod memory;
pub mod parse_extract;
pub mod politeness;
pub mod storage_sqlite;
pub mod synthetic;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use goodfetch_runtime::{Threads, named};

use crate::schema::{MicroError, TrialMode, WorkerOutput, WorkloadDescriptor};
use crate::workloads::dev_descriptor;

/// Runtime options passed to a microbenchmark worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrickRunOptions {
    /// Active measurement mode (`counted` or `wall`).
    pub mode: TrialMode,
    /// Optional scale override (for example `10000`, `100000`, `1000000`, `10000000`).
    pub scale_override: Option<u64>,
    /// Optional `GOODFETCH_BROWSERS_PATH` root resolved in `main` (never read via
    /// `std::env::var_os` inside library modules).
    pub browsers_path: Option<PathBuf>,
    /// Optional `GOODFETCH_HOME` root resolved in `main` for default Browser cache lookup.
    pub goodfetch_home: Option<PathBuf>,
}

impl BrickRunOptions {
    /// Resolves the workload scale count for the active mode, respecting
    /// `scale_override` and clamping to at least `1`.
    #[must_use]
    pub fn scale(&self, counted_default: u64, wall_default: u64) -> u64 {
        self.scale_override
            .unwrap_or(match self.mode {
                TrialMode::Counted => counted_default,
                TrialMode::Wall => wall_default,
            })
            .max(1)
    }
}

/// Builds a named multi-thread Tokio runtime for a microbenchmark brick through
/// `goodfetch-runtime` (ADR 0081).
///
/// # Errors
///
/// Returns [`MicroError::WorkerFailed`] if the OS refuses to spawn runtime threads.
pub fn build_runtime(
    brick_label: &str,
    workers: usize,
    blocking: usize,
) -> Result<tokio::runtime::Runtime, MicroError> {
    let worker_count = NonZeroUsize::new(workers.max(1));
    let blocking_count =
        NonZeroUsize::new(blocking.max(1)).expect("invariant: max(1) is always non-zero");
    named(Threads {
        workers: worker_count,
        blocking: blocking_count,
    })
    .map_err(|err| MicroError::WorkerFailed {
        brick: brick_label.to_owned(),
        detail: format!("failed to build Tokio runtime: {err}"),
    })
}

/// Static specification of one targetable Layer 1 brick case.
#[derive(Clone, Copy, Debug)]
pub struct BrickSpec {
    /// Brick family name (`http-fetch`, `parse-extract`, `frontier`, ...).
    pub family: &'static str,
    /// Case name within the family (`h1-reuse`, `dom-query-tree`, ...).
    pub case: &'static str,
    /// One-line summary shown by `--list`.
    pub description: &'static str,
    /// Label describing one completed workload unit.
    pub unit_label: &'static str,
    /// Default scale units for this brick case.
    pub default_scale: u64,
    /// Whether this brick relies on `adblock` hash seeding (requires median-of-3 Callgrind).
    pub adblock_seeded: bool,
    /// Opt-in heavy scale mode (excluded from whole-family sweeps unless named explicitly as `<family>/<case>`).
    pub opt_in_scale: bool,
    /// Existing workspace crate bench/example target referenced or reused without `#[path]` duplication.
    pub workspace_target: Option<&'static str>,
    /// Execution entry point running inside the isolated worker process.
    pub run: fn(&BrickRunOptions) -> Result<WorkerOutput, MicroError>,
}

impl BrickSpec {
    /// Full `<family>/<case>` identifier.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}/{}", self.family, self.case)
    }

    /// Builds the deterministic Layer 1 [`WorkloadDescriptor`] for this brick.
    #[must_use]
    pub fn workload_descriptor(&self, scale_override: Option<u64>) -> WorkloadDescriptor {
        let scale = scale_override.unwrap_or(self.default_scale);
        let mut params = BTreeMap::new();
        params.insert("unit_label".to_owned(), self.unit_label.to_owned());
        if self.adblock_seeded {
            params.insert("callgrind_aggregation".to_owned(), "median_of_3".to_owned());
        }
        if let Some(target) = self.workspace_target {
            params.insert("workspace_target".to_owned(), target.to_owned());
        }
        dev_descriptor(self.family, self.case, scale, params)
    }
}

/// Returns every registered Layer 1 microbenchmark brick in deterministic order.
#[must_use]
pub fn all_bricks() -> Vec<&'static BrickSpec> {
    let mut bricks: Vec<&'static BrickSpec> = Vec::new();
    bricks.extend(synthetic::BRICKS.iter());
    bricks.extend(http_fetch::BRICKS.iter());
    bricks.extend(parse_extract::BRICKS.iter());
    bricks.extend(frontier::BRICKS.iter());
    bricks.extend(storage_sqlite::BRICKS.iter());
    bricks.extend(memory::BRICKS.iter());
    bricks.extend(politeness::BRICKS.iter());
    bricks.extend(ipc_runtime::BRICKS.iter());
    bricks.extend(browser_cdp::BRICKS.iter());
    bricks
}

/// Resolves a CLI selector (`<family>` or `<family>/<case>`) to one or more
/// matching [`BrickSpec`]s.
///
/// Whole-family selectors skip `opt_in_scale` cases (such as `frontier/spill-10m`);
/// pass `<family>/<case>` explicitly to target an opt-in scale tier.
///
/// # Errors
///
/// Returns [`MicroError::UnknownTarget`] when no registered family or case matches.
pub fn resolve_target(target: &str) -> Result<Vec<&'static BrickSpec>, MicroError> {
    let bricks = all_bricks();
    if let Some((family, case)) = target.split_once('/') {
        let matched: Vec<&'static BrickSpec> = bricks
            .into_iter()
            .filter(|b| b.family == family && b.case == case)
            .collect();
        if matched.is_empty() {
            return Err(MicroError::UnknownTarget {
                target: target.to_owned(),
            });
        }
        return Ok(matched);
    }

    let matched: Vec<&'static BrickSpec> = bricks
        .into_iter()
        .filter(|b| b.family == target && !b.opt_in_scale)
        .collect();
    if matched.is_empty() {
        return Err(MicroError::UnknownTarget {
            target: target.to_owned(),
        });
    }
    Ok(matched)
}
