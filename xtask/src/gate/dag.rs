//! Declarative resource-token step DAG model and deterministic scheduler (`S3`,
//! spec `#4312` / `#4331`).
//!
//! Pure scheduling layer decoupled from OS process execution through
//! [`StepExecutor`]: models step dependencies, exclusive barriers (`windows`,
//! `SharedCargoTarget`), CPU/memory token pools, stage-level fail-fast, T2
//! circuit-breaker halting, `GOODFETCH_GATE_ONLY`, and typed [`StepOutcome`]s.
//!
//! Size: one cohesive concern — the declarative step graph, resource-token
//! pool, plan resolver, and deterministic DAG scheduling loop.
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a host CLI tool outside the engine loom/sync policy (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Result, bail};

use super::budget::{derive_docs_browser_concurrency, derive_runner_grants};
use super::plan::{StepScope, StepScopeKind, is_valid_commit_sha};
use super::steps::{Kind, Stage, Step};

/// Minimum allocated core budget required before Vitest and/or pytest are
/// permitted to overlap with Playwright (`S4`, owner decision `P15`, spec
/// `#4312` / `#4333`; adjusted `20 -> 12` in Spec H-C / `H7-T2` so T2 still
/// overlaps cleanly under co-tenant budgets of 12–19 cores). Below this
/// threshold the three non-Rust runners execute strictly serially at their full
/// per-runner grants.
pub(crate) const NON_RUST_OVERLAP_MIN_CORES: usize = 12;

/// Exclusive lock tokens guarding shared mutable workspaces or whole-host
/// execution barriers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ExclusiveToken {
    /// Steps that build or run against the shared Cargo target directory
    /// (`cross-compile`, `quick`, `pre-merge`, `t2-suite`, `stress`, `kennel`,
    /// etc.) so sibling steps never race on shared executables or artifacts.
    SharedCargoTarget,
    /// T3 phases reading or writing the debug Cargo target profile directory.
    TargetDebug,
    /// T3 phases building or running release / bench Cargo targets (`counts-deep`, `perf`).
    TargetRelease,
    /// T3 phases writing to shared transient JUnit output paths (`target/nextest/<profile>/junit.xml`, `target/junit/`).
    JunitShared,
    /// T3 phases exercising the host Docker daemon (`docker-sinks`).
    Docker,
    /// T3 phases mounting FUSE / LazyFS fault-injection filesystems (`lazyfs-smoke`).
    Fuse,
    /// T3 phases creating or pruning auxiliary worktrees against the shared git common dir (`heavy-stress`, `perf`).
    GitCommon,
    /// T3 phases operating inside the isolated `fuzz-nightly` worktree (`fuzz-build`, `fuzz-run`, `fuzz-32`).
    FuzzWorktree,
    /// Serializes Vitest, Playwright, and pytest whenever `budget_cores` is
    /// below [`NON_RUST_OVERLAP_MIN_CORES`] so Playwright never contends with
    /// sibling runners for CPU or memory on constrained hosts.
    NonRustSerial,
    /// Whole-host exclusive execution barrier (`windows` under Wine, `Kind::After`,
    /// `junit-scan`, non-folded `fuzz-run`), which starts only after every other
    /// step has completed and been recorded.
    ExclusiveHost,
}

impl ExclusiveToken {
    /// Stable kebab-case label used in T3 schedule plan output and diagnostics.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SharedCargoTarget => "shared-cargo-target",
            Self::TargetDebug => "target-debug",
            Self::TargetRelease => "target-release",
            Self::JunitShared => "junit-shared",
            Self::Docker => "docker",
            Self::Fuse => "fuse",
            Self::GitCommon => "git-common",
            Self::FuzzWorktree => "fuzz-worktree",
            Self::NonRustSerial => "non-rust-serial",
            Self::ExclusiveHost => "exclusive-host",
        }
    }
}

/// Resource-token demand of one DAG node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResourceDemand {
    pub(crate) cpu_tokens: usize,
    pub(crate) memory_gib_tokens: u64,
    pub(crate) exclusive: Option<ExclusiveToken>,
}

/// Active resource-token pool sized from the gate's portable budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TokenPool {
    pub(crate) total_cpu: usize,
    pub(crate) total_memory_gib: u64,
    used_cpu: usize,
    used_memory_gib: u64,
    active_exclusives: BTreeSet<ExclusiveToken>,
    active_count: usize,
}

impl TokenPool {
    pub(crate) fn new(total_cpu: usize, total_memory_gib: u64) -> Self {
        Self {
            total_cpu: total_cpu.max(1),
            total_memory_gib: total_memory_gib.max(1),
            used_cpu: 0,
            used_memory_gib: 0,
            active_exclusives: BTreeSet::new(),
            active_count: 0,
        }
    }

    fn effective(&self, demand: ResourceDemand) -> (usize, u64) {
        (
            demand.cpu_tokens.clamp(1, self.total_cpu),
            demand.memory_gib_tokens.clamp(1, self.total_memory_gib),
        )
    }

    #[cfg(test)]
    pub(crate) fn can_acquire(&self, demand: ResourceDemand) -> bool {
        self.can_acquire_with_extras(demand, &[])
    }

    pub(crate) fn can_acquire_with_extras(
        &self,
        demand: ResourceDemand,
        extras: &[ExclusiveToken],
    ) -> bool {
        if self
            .active_exclusives
            .contains(&ExclusiveToken::ExclusiveHost)
        {
            return false;
        }
        let all_tokens = demand.exclusive.iter().chain(extras.iter()).copied();
        for token in all_tokens {
            if token == ExclusiveToken::ExclusiveHost {
                if self.active_count != 0 {
                    return false;
                }
            } else if self.active_exclusives.contains(&token) {
                return false;
            }
        }
        let (cpu, mem) = self.effective(demand);
        self.used_cpu.saturating_add(cpu) <= self.total_cpu
            && self.used_memory_gib.saturating_add(mem) <= self.total_memory_gib
    }

    pub(crate) fn can_acquire_with_reservation(
        &self,
        demand: ResourceDemand,
        extras: &[ExclusiveToken],
        reserve_cpu: usize,
        reserve_mem: u64,
    ) -> bool {
        if !self.can_acquire_with_extras(demand, extras) {
            return false;
        }
        let (cpu, mem) = self.effective(demand);
        self.used_cpu
            .saturating_add(cpu)
            .saturating_add(reserve_cpu)
            <= self.total_cpu
            && self
                .used_memory_gib
                .saturating_add(mem)
                .saturating_add(reserve_mem)
                <= self.total_memory_gib
    }

    #[cfg(test)]
    pub(crate) fn acquire(&mut self, demand: ResourceDemand) {
        self.acquire_with_extras(demand, &[]);
    }

    pub(crate) fn acquire_with_extras(
        &mut self,
        demand: ResourceDemand,
        extras: &[ExclusiveToken],
    ) {
        let (cpu, mem) = self.effective(demand);
        self.used_cpu = self.used_cpu.saturating_add(cpu);
        self.used_memory_gib = self.used_memory_gib.saturating_add(mem);
        for token in demand.exclusive.iter().chain(extras.iter()).copied() {
            self.active_exclusives.insert(token);
        }
        self.active_count = self.active_count.saturating_add(1);
    }

    #[cfg(test)]
    pub(crate) fn try_acquire_with_extras(
        &mut self,
        demand: ResourceDemand,
        extras: &[ExclusiveToken],
    ) -> bool {
        if !self.can_acquire_with_extras(demand, extras) {
            return false;
        }
        self.acquire_with_extras(demand, extras);
        true
    }

    #[cfg(test)]
    pub(crate) fn release(&mut self, demand: ResourceDemand) {
        self.release_with_extras(demand, &[]);
    }

    pub(crate) fn release_with_extras(
        &mut self,
        demand: ResourceDemand,
        extras: &[ExclusiveToken],
    ) {
        let (cpu, mem) = self.effective(demand);
        self.used_cpu = self.used_cpu.saturating_sub(cpu);
        self.used_memory_gib = self.used_memory_gib.saturating_sub(mem);
        for token in demand.exclusive.iter().chain(extras.iter()) {
            self.active_exclusives.remove(token);
        }
        self.active_count = self.active_count.saturating_sub(1);
    }

    /// Releases `delta` CPU tokens from a running node whose live demand was
    /// downgraded (e.g. `perf` announcing `<= 2` active measurements).
    pub(crate) fn release_cpu_tokens(&mut self, delta: usize) {
        self.used_cpu = self.used_cpu.saturating_sub(delta);
    }

    #[cfg(test)]
    pub(crate) const fn used_cpu(&self) -> usize {
        self.used_cpu
    }

    /// Temporarily releases only the CPU and memory tokens of `demand` while
    /// keeping any [`ExclusiveToken`] and `active_count` held (used when a
    /// parent suite delegates its non-Rust phase to a nested DAG sharing this
    /// pool).
    pub(crate) fn release_compute(&mut self, demand: ResourceDemand) {
        let (cpu, mem) = self.effective(demand);
        self.used_cpu = self.used_cpu.saturating_sub(cpu);
        self.used_memory_gib = self.used_memory_gib.saturating_sub(mem);
    }

    /// Reacquires the CPU and memory tokens previously released by
    /// [`Self::release_compute`] before the outer scheduler releases `demand`.
    pub(crate) fn reacquire_compute(&mut self, demand: ResourceDemand) {
        let (cpu, mem) = self.effective(demand);
        self.used_cpu = self.used_cpu.saturating_add(cpu);
        self.used_memory_gib = self.used_memory_gib.saturating_add(mem);
    }

    pub(crate) fn has_used_compute(&self) -> bool {
        self.used_cpu > 0 || self.used_memory_gib > 0
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> (usize, u64, usize) {
        (self.used_cpu, self.used_memory_gib, self.active_count)
    }
}

/// Planned action resolved for a DAG node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepAction {
    Run,
    Part,
    Reuse,
    Covered,
    Left,
    NotReached,
    RedElsewhere,
    OnlyFiltered,
    Skipped,
}

/// Normalized outcome of a DAG node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepVerdict {
    Passed,
    Failed,
    Reused,
    Covered,
    Left,
    RedElsewhere,
    Skipped,
    Halted,
}

/// Failure classification attached to a [`StepOutcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureClass {
    None,
    StepFailed,
    RatchetWaived,
    CircuitBreakerHalted,
    RedElsewhere,
}

/// Structured, typed outcome produced for every node in the gate DAG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StepOutcome {
    pub(crate) step: String,
    pub(crate) stage: Stage,
    pub(crate) action: StepAction,
    pub(crate) raw_exit_status: Option<i32>,
    pub(crate) verdict: StepVerdict,
    pub(crate) elapsed_secs: u64,
    pub(crate) failure_class: FailureClass,
    pub(crate) log_path: Option<PathBuf>,
    pub(crate) junit_path: Option<PathBuf>,
    pub(crate) halted: bool,
    pub(crate) reason: Option<String>,
}

/// Parsed step entry from `xtask gate steps` (supporting custom test listings).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedStep {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) stage: Stage,
    pub(crate) just: Vec<String>,
}

/// One node in the declarative gate step DAG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DagNode {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) stage: Stage,
    pub(crate) just: Vec<String>,
    pub(crate) depends_on: Vec<String>,
    pub(crate) skip_if_failed: Vec<String>,
    pub(crate) pre_skipped_reason: Option<String>,
    pub(crate) env_overrides: Vec<(String, String)>,
    pub(crate) junit_path: Option<PathBuf>,
    pub(crate) demand: ResourceDemand,
}

fn is_heavy_step_name(name: &str) -> bool {
    matches!(
        Step::from_name(name),
        Some(
            Step::CrossCompile
                | Step::Quick
                | Step::PreMerge
                | Step::T2Suite
                | Step::Stress
                | Step::SmokeJourneys
                | Step::Kennel
                | Step::Msrv
                | Step::FeatureCombinations
        )
    )
}

fn is_heavy_critical_step(node: &DagNode, total_cpu: usize) -> bool {
    node.kind == Kind::Step
        && node.demand.exclusive == Some(ExclusiveToken::SharedCargoTarget)
        && (is_heavy_step_name(&node.name)
            || (total_cpu >= 4 && node.demand.cpu_tokens >= total_cpu / 2))
}

/// Computes the resource-token demand for a listed step against the gate's
/// portable CPU and memory budget.
pub(crate) fn step_demand(
    name: &str,
    kind: Kind,
    total_cpu: usize,
    total_memory_gib: u64,
) -> ResourceDemand {
    let total_cpu = total_cpu.max(1);
    let total_memory_gib = total_memory_gib.max(1);
    match kind {
        Kind::After => ResourceDemand {
            cpu_tokens: total_cpu,
            memory_gib_tokens: total_memory_gib,
            exclusive: Some(ExclusiveToken::ExclusiveHost),
        },
        Kind::Beside => {
            let grants = derive_runner_grants(total_cpu, total_memory_gib);
            let (cpu_tokens, memory_gib_tokens) = match Step::from_name(name) {
                Some(Step::Tlc) => (
                    grants.tlc_workers.clamp(1, total_cpu),
                    grants.tlc_heap_mb.div_ceil(1024).clamp(1, total_memory_gib),
                ),
                Some(Step::Miri) => (
                    grants.miri_jobs.clamp(1, total_cpu),
                    (total_memory_gib / 4).clamp(1, 8).min(total_memory_gib),
                ),
                Some(Step::Loom) => (
                    grants.loom_jobs.clamp(1, total_cpu),
                    (total_memory_gib / 4).clamp(1, 8).min(total_memory_gib),
                ),
                _ => (
                    (total_cpu / 4).clamp(1, 4).min(total_cpu),
                    (total_memory_gib / 4).clamp(1, 8).min(total_memory_gib),
                ),
            };
            ResourceDemand {
                cpu_tokens,
                memory_gib_tokens,
                exclusive: None,
            }
        }
        Kind::Step => {
            if matches!(Step::from_name(name), Some(Step::DocsSiteAxe)) {
                let grants = derive_runner_grants(total_cpu, total_memory_gib);
                return ResourceDemand {
                    // `execute_docs_site_axe` inherits `PLAYWRIGHT_WORKERS` (`cores / 2`),
                    // so reserve the Playwright worker count (at least `docs_axe_concurrency`
                    // and 2) to prevent a third heavy step such as `miri` from oversubscribing
                    // the cgroup alongside `t2-suite` + `docs-site-axe`.
                    cpu_tokens: grants
                        .playwright_workers
                        .max(grants.docs_axe_concurrency)
                        .max(2)
                        .min(total_cpu),
                    memory_gib_tokens: (total_memory_gib / 4).clamp(1, 8).min(total_memory_gib),
                    exclusive: None,
                };
            }
            if matches!(
                Step::from_name(name),
                Some(Step::Audit | Step::DocsSiteBuild | Step::DocsSiteLinks)
            ) {
                return ResourceDemand {
                    cpu_tokens: (total_cpu / 4).clamp(1, 4).min(total_cpu),
                    memory_gib_tokens: (total_memory_gib / 4).clamp(1, 8).min(total_memory_gib),
                    exclusive: None,
                };
            }
            let heavy = is_heavy_step_name(name);
            let cpu = if heavy {
                (total_cpu / 2).max(1)
            } else {
                (total_cpu / 4).clamp(1, 4)
            };
            let mem = if heavy {
                (total_memory_gib / 2).max(1)
            } else {
                (total_memory_gib / 4).clamp(1, 8)
            };
            ResourceDemand {
                cpu_tokens: cpu,
                memory_gib_tokens: mem,
                exclusive: Some(ExclusiveToken::SharedCargoTarget),
            }
        }
    }
}

/// Builds the declarative gate step DAG from parsed `xtask gate steps` entries:
/// - Cargo-invoking host steps (`Kind::Step`) serialize within each stage
///   and hold [`ExclusiveToken::SharedCargoTarget`], preventing `kennel` or
///   `stress` from racing with shared-target suites.
/// - Non-Cargo host steps (`audit`, `docs-site-build`, `docs-site-links`,
///   `docs-site-axe`) drop [`ExclusiveToken::SharedCargoTarget`] and overlap
///   their stage via explicit data dependencies (`docs-site-build` ->
///   consumers) without ever overlapping Cargo steps (`R-7`, `#4529`).
/// - `Kind::Beside` steps overlap concurrently within [`TokenPool`] CPU/RAM caps.
/// - `Kind::After` steps (`windows`) depend on every non-`After` step and hold
///   [`ExclusiveToken::ExclusiveHost`] so they run strictly alone at the end.
pub(crate) fn build_dag(
    entries: &[ListedStep],
    total_cpu: usize,
    total_memory_gib: u64,
) -> Vec<DagNode> {
    let non_after_names: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind != Kind::After)
        .map(|entry| entry.name.clone())
        .collect();
    let has_docs_site_build = entries
        .iter()
        .any(|other| other.name == Step::DocsSiteBuild.name());
    let has_lint_documents = entries
        .iter()
        .any(|other| other.name == Step::LintDocuments.name());

    let mut nodes = Vec::with_capacity(entries.len());
    let mut last_host_by_stage: BTreeMap<Stage, String> = BTreeMap::new();
    let mut last_after: Option<String> = None;

    for entry in entries {
        let mut depends_on = Vec::new();
        match entry.kind {
            Kind::Step => match Step::from_name(&entry.name) {
                Some(Step::Audit) => {
                    // Non-Cargo advisory audit overlaps Stage::PreFilter without
                    // holding SharedCargoTarget while preserving stage fail-fast.
                }
                Some(Step::DocsSiteBuild) => {
                    // In Form::Docs, ci/pre-merge.sh skips pre-stage docs-samples
                    // extraction; wait for lint-documents so the two steps never
                    // race on target/docs-samples/.
                    if has_lint_documents {
                        depends_on.push(Step::LintDocuments.name().to_owned());
                    }
                }
                Some(Step::DocsSiteLinks | Step::DocsSiteAxe) => {
                    if has_docs_site_build {
                        depends_on.push(Step::DocsSiteBuild.name().to_owned());
                    }
                }
                other => {
                    if let Some(prev) = last_host_by_stage.get(&entry.stage) {
                        depends_on.push(prev.clone());
                    }
                    if has_docs_site_build
                        && matches!(
                            other,
                            Some(Step::DocsSamplesChanged | Step::T2Suite | Step::PreMerge)
                        )
                        && !depends_on.iter().any(|d| d == Step::DocsSiteBuild.name())
                    {
                        depends_on.push(Step::DocsSiteBuild.name().to_owned());
                    }
                    last_host_by_stage.insert(entry.stage, entry.name.clone());
                }
            },
            Kind::Beside => {}
            Kind::After => {
                depends_on.extend(non_after_names.iter().cloned());
                if let Some(prev_after) = &last_after {
                    depends_on.push(prev_after.clone());
                }
                last_after = Some(entry.name.clone());
            }
        }
        nodes.push(DagNode {
            name: entry.name.clone(),
            kind: entry.kind,
            stage: entry.stage,
            just: entry.just.clone(),
            depends_on,
            skip_if_failed: Vec::new(),
            pre_skipped_reason: None,
            env_overrides: Vec::new(),
            junit_path: None,
            demand: step_demand(&entry.name, entry.kind, total_cpu, total_memory_gib),
        });
    }
    nodes
}

/// Per-runner worker and memory-token allocation for the three split non-Rust
/// suite units (`vitest`, `playwright`, `pytest`; `S4`, spec `#4312` / `#4333`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NonRustGrants {
    pub(crate) overlap: bool,
    pub(crate) playwright_workers: usize,
    pub(crate) docs_page_concurrency: usize,
    pub(crate) docs_axe_concurrency: usize,
    pub(crate) vitest_workers: usize,
    pub(crate) pytest_workers: usize,
    pub(crate) playwright_memory_gib: u64,
    pub(crate) vitest_memory_gib: u64,
    pub(crate) pytest_memory_gib: u64,
}

/// Computes bounded worker grants and memory-token demands for the split
/// non-Rust DAG units:
/// - Below [`NON_RUST_OVERLAP_MIN_CORES`], runners serialize and each receives
///   its full [`derive_runner_grants`] worker count.
/// - At or above [`NON_RUST_OVERLAP_MIN_CORES`], all three runners are sized to
///   fit concurrently inside `budget_cores` (`pw + vitest + pytest <= cores`,
///   e.g. `pw=6, vitest=9, pytest=9` on a 24-core budget) so pytest starts
///   immediately at `t=0` alongside sharded Playwright and Vitest (`#4382`).
pub(crate) fn derive_non_rust_grants(budget_cores: usize, budget_memory_gib: u64) -> NonRustGrants {
    let cores = budget_cores.max(1);
    let mem = budget_memory_gib.max(1);
    let full = derive_runner_grants(cores, mem);
    let overlap = cores >= NON_RUST_OVERLAP_MIN_CORES;
    let (
        playwright_workers,
        vitest_workers,
        pytest_workers,
        docs_page_concurrency,
        docs_axe_concurrency,
    ) = if overlap {
        let pw = (cores / 4).clamp(2, full.playwright_workers);
        let sibling_headroom = (cores.saturating_sub(pw) / 2).max(2);
        let vt = full.vitest_workers.min(sibling_headroom);
        let py = full.pytest_workers.min(sibling_headroom);
        let (page_conc, axe_conc) = derive_docs_browser_concurrency(pw, mem);
        (pw, vt, py, page_conc, axe_conc)
    } else {
        (
            full.playwright_workers,
            full.vitest_workers,
            full.pytest_workers,
            full.docs_page_concurrency,
            full.docs_axe_concurrency,
        )
    };
    let playwright_memory_gib = u64::try_from(playwright_workers)
        .unwrap_or(16)
        .max(4)
        .min(mem);
    let vitest_memory_gib = u64::try_from(vitest_workers.div_ceil(2))
        .unwrap_or(6)
        .max(2)
        .min(mem);
    let pytest_memory_gib = u64::try_from(pytest_workers.div_ceil(2))
        .unwrap_or(6)
        .max(2)
        .min(mem);

    NonRustGrants {
        overlap,
        playwright_workers,
        docs_page_concurrency,
        docs_axe_concurrency,
        vitest_workers,
        pytest_workers,
        playwright_memory_gib,
        vitest_memory_gib,
        pytest_memory_gib,
    }
}

/// Which non-Rust members the split non-Rust DAG runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum NonRustScope {
    /// Full-workspace `--shuffled-all` across Vitest, Playwright, and pytest
    /// (`Form::All` / `T3`, `Batch`, `Changed`, `Action::Run`, or `Release`).
    #[default]
    ShuffledAll,
    /// Member-scoped `Form::T2` (`N7`, owner decision `P12`, spec `#4342` /
    /// `#4345`): invoke only the runners owning at least one planned non-Rust
    /// member, passing those planned members without `--shuffled-all` so the
    /// head's tree-derived order seed still orders affected packages while
    /// untouched non-Rust suites carry signed ancestor passes.
    Members {
        vitest: Vec<String>,
        playwright: Vec<String>,
        pytest: Vec<String>,
    },
}

impl NonRustScope {
    /// Whether at least one non-Rust test runner must execute.
    pub(crate) const fn has_runners(&self) -> bool {
        match self {
            Self::ShuffledAll => true,
            Self::Members {
                vitest,
                playwright,
                pytest,
            } => !vitest.is_empty() || !playwright.is_empty() || !pytest.is_empty(),
        }
    }
}

struct RunnerNodeSpec<'a> {
    name: &'a str,
    suite_name: &'a str,
    flag: &'a str,
    shuffled_all: bool,
    members: &'a [String],
    depends_on: Vec<String>,
    extra_env: Vec<(&'static str, String)>,
    cpu_tokens: usize,
    memory_gib_tokens: u64,
    exclusive: Option<ExclusiveToken>,
}

fn non_rust_runner_node(spec: RunnerNodeSpec<'_>) -> DagNode {
    let mut env_overrides = vec![
        (
            "GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY".to_owned(),
            "1".to_owned(),
        ),
        (
            "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
            "1".to_owned(),
        ),
    ];
    env_overrides.extend(
        spec.extra_env
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value)),
    );
    let mut just = vec!["test".to_owned(), spec.suite_name.to_owned()];
    if spec.shuffled_all {
        just.push("--shuffled-all".to_owned());
    }
    just.push(spec.flag.to_owned());
    just.extend(spec.members.iter().cloned());
    DagNode {
        name: spec.name.to_owned(),
        kind: Kind::Step,
        stage: Stage::T2Integration,
        just,
        depends_on: spec.depends_on,
        skip_if_failed: Vec::new(),
        pre_skipped_reason: None,
        env_overrides,
        junit_path: Some(PathBuf::from(format!("target/junit/{}.xml", spec.name))),
        demand: ResourceDemand {
            cpu_tokens: spec.cpu_tokens,
            memory_gib_tokens: spec.memory_gib_tokens,
            exclusive: spec.exclusive,
        },
    }
}

struct ResolvedNonRustScope<'a> {
    shuffled_all: bool,
    vitest: Option<&'a [String]>,
    playwright: Option<&'a [String]>,
    pytest: Option<&'a [String]>,
}

impl<'a> ResolvedNonRustScope<'a> {
    fn from_scope(scope: &'a NonRustScope) -> Self {
        match scope {
            NonRustScope::ShuffledAll => Self {
                shuffled_all: true,
                vitest: Some(&[]),
                playwright: Some(&[]),
                pytest: Some(&[]),
            },
            NonRustScope::Members {
                vitest,
                playwright,
                pytest,
            } => Self {
                shuffled_all: false,
                vitest: (!vitest.is_empty()).then_some(vitest.as_slice()),
                playwright: (!playwright.is_empty()).then_some(playwright.as_slice()),
                pytest: (!pytest.is_empty()).then_some(pytest.as_slice()),
            },
        }
    }
}

fn build_docs_samples_check_node(
    base_dep: Vec<String>,
    resolved: &ResolvedNonRustScope<'_>,
    rust_doctests_dep: Option<&str>,
    doctests_failed: bool,
) -> DagNode {
    let mut docs_deps = base_dep;
    let mut docs_skip_if_failed = Vec::new();
    if resolved.vitest.is_some() {
        docs_deps.push("vitest".to_owned());
        docs_skip_if_failed.push("vitest".to_owned());
    }
    if resolved.playwright.is_some() {
        docs_deps.push("playwright".to_owned());
    }
    if resolved.pytest.is_some() {
        docs_deps.push("pytest".to_owned());
    }
    if let Some(dep) = rust_doctests_dep {
        docs_skip_if_failed.push(dep.to_owned());
    }
    DagNode {
        name: "docs-samples-check".to_owned(),
        kind: Kind::Step,
        stage: Stage::T2Integration,
        just: vec!["_docs-samples-check".to_owned()],
        depends_on: docs_deps,
        skip_if_failed: docs_skip_if_failed,
        pre_skipped_reason: doctests_failed
            .then(|| "skipped because doctests did not pass".to_owned()),
        env_overrides: Vec::new(),
        junit_path: None,
        demand: ResourceDemand {
            cpu_tokens: 1,
            memory_gib_tokens: 1,
            exclusive: None,
        },
    }
}

/// Builds the split non-Rust suite DAG (`vitest`, `playwright`, `pytest`, and
/// post-runner `docs-samples-check`; `S4`, spec `#4312` / `#4333`, extended
/// for member-scoped `T2` under `N7`, spec `#4342` / `#4345`).
///
/// When `budget_cores >= NON_RUST_OVERLAP_MIN_CORES`, Playwright, Vitest, and
/// pytest have no mutual serial edges and overlap under [`TokenPool`] CPU and
/// memory token caps (Playwright is ordered first so it always starts at `t=0`
/// alongside Vitest/pytest). Below `20` cores, the present runners carry
/// [`ExclusiveToken::NonRustSerial`] and serial dependency edges in
/// `vitest -> playwright -> pytest` order at their full per-runner grants.
pub(crate) fn build_non_rust_dag(
    suite_name: &str,
    budget_cores: usize,
    budget_memory_gib: u64,
    rust_doctests_dep: Option<&str>,
    doctests_failed: bool,
    scope: &NonRustScope,
) -> Vec<DagNode> {
    let grants = derive_non_rust_grants(budget_cores, budget_memory_gib);
    let exclusive = (!grants.overlap).then_some(ExclusiveToken::NonRustSerial);
    let base_dep: Vec<String> = rust_doctests_dep.into_iter().map(str::to_owned).collect();
    let resolved = ResolvedNonRustScope::from_scope(scope);
    let serial_deps = |prev: Option<&str>| {
        let mut deps = base_dep.clone();
        if !grants.overlap
            && let Some(prev) = prev
        {
            deps.push(prev.to_owned());
        }
        deps
    };

    let mut last_serial: Option<&str> = None;
    let vitest = resolved.vitest.map(|members| {
        last_serial = Some("vitest");
        non_rust_runner_node(RunnerNodeSpec {
            name: "vitest",
            suite_name,
            flag: "--vitest-only",
            shuffled_all: resolved.shuffled_all,
            members,
            depends_on: base_dep.clone(),
            extra_env: vec![(
                "GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS",
                grants.vitest_workers.to_string(),
            )],
            cpu_tokens: grants.vitest_workers,
            memory_gib_tokens: grants.vitest_memory_gib,
            exclusive,
        })
    });
    let playwright = resolved.playwright.map(|members| {
        let deps = serial_deps(last_serial);
        last_serial = Some("playwright");
        non_rust_runner_node(RunnerNodeSpec {
            name: "playwright",
            suite_name,
            flag: "--playwright-only",
            shuffled_all: resolved.shuffled_all,
            members,
            depends_on: deps,
            extra_env: vec![
                (
                    "GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS",
                    grants.playwright_workers.to_string(),
                ),
                (
                    "GOODFETCH_GATE_RUNTIME_GRANT_DOCS_PAGE_CONCURRENCY",
                    grants.docs_page_concurrency.to_string(),
                ),
                (
                    "GOODFETCH_GATE_RUNTIME_GRANT_DOCS_AXE_CONCURRENCY",
                    grants.docs_axe_concurrency.to_string(),
                ),
            ],
            cpu_tokens: grants.playwright_workers,
            memory_gib_tokens: grants.playwright_memory_gib,
            exclusive,
        })
    });
    let pytest = resolved.pytest.map(|members| {
        non_rust_runner_node(RunnerNodeSpec {
            name: "pytest",
            suite_name,
            flag: "--pytest-only",
            shuffled_all: resolved.shuffled_all,
            members,
            depends_on: serial_deps(last_serial),
            extra_env: vec![(
                "GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS",
                grants.pytest_workers.to_string(),
            )],
            cpu_tokens: grants.pytest_workers,
            memory_gib_tokens: grants.pytest_memory_gib,
            exclusive,
        })
    });

    let docs_samples_check =
        build_docs_samples_check_node(base_dep, &resolved, rust_doctests_dep, doctests_failed);
    let ordered = if grants.overlap {
        [playwright, vitest, pytest]
    } else {
        [vitest, playwright, pytest]
    };
    ordered
        .into_iter()
        .flatten()
        .chain(std::iter::once(docs_samples_check))
        .collect()
}

/// Key-value text reader matching `ci/output-value.sh`: requires every queried
/// key to appear exactly once, failing closed with `` `<key>=` `` otherwise.
#[derive(Clone, Debug, Default)]
pub(crate) struct KeyValues {
    values: BTreeMap<String, Vec<String>>,
}

impl KeyValues {
    pub(crate) fn parse(text: &str) -> Self {
        let mut values: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for line in text.lines() {
            if let Some((key, val)) = line.split_once('=') {
                values
                    .entry(key.to_owned())
                    .or_default()
                    .push(val.to_owned());
            }
        }
        Self { values }
    }

    pub(crate) fn require(&self, key: &str) -> Result<&str> {
        match self.values.get(key) {
            Some(list) if list.len() == 1 => Ok(list[0].as_str()),
            Some(list) => bail!("output has {} `{key}=` lines, expected 1", list.len()),
            None => bail!("output has no `{key}=` line"),
        }
    }

    pub(crate) fn optional(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .and_then(|list| (list.len() == 1).then(|| list[0].as_str()))
    }
}

/// Parses `xtask gate steps` key-value output into validated [`ListedStep`] entries.
pub(crate) fn parse_listing(text: &str) -> Result<Vec<ListedStep>> {
    let kv = KeyValues::parse(text);
    let order = kv.require("steps")?;
    let mut entries = Vec::new();
    for name in order.split_whitespace() {
        let stage = parse_stage(kv.require(&format!("{name}.stage"))?)?;
        let kind = parse_kind(name, kv.require(&format!("{name}.kind"))?)?;
        let just: Vec<String> = kv
            .require(&format!("{name}.just"))?
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        entries.push(ListedStep {
            name: name.to_owned(),
            kind,
            stage,
            just,
        });
    }
    Ok(entries)
}

fn parse_stage(raw: &str) -> Result<Stage> {
    match raw {
        "pre-filter" => Ok(Stage::PreFilter),
        "quick-and-lint" => Ok(Stage::QuickAndLint),
        "t2-integration" => Ok(Stage::T2Integration),
        other => bail!("unknown gate stage `{other}`"),
    }
}

fn parse_kind(step: &str, raw: &str) -> Result<Kind> {
    match raw {
        "step" => Ok(Kind::Step),
        "beside" => Ok(Kind::Beside),
        "after" => Ok(Kind::After),
        other => bail!("the kind of {step} is {other}, not step, beside or after"),
    }
}

/// Parsed plan header validated before any step starts.
#[derive(Clone, Debug, Default)]
pub(crate) struct PlanHeader {
    pub(crate) previous: String,
    pub(crate) planned_head: String,
    pub(crate) perf_base: Option<String>,
    pub(crate) host_tag: Option<String>,
    pub(crate) earned_file: Option<String>,
}

/// Three-state record outcome for a gate step (`E7`, ADR 0135 `P1`/`P2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordStatus {
    Pass,
    Waived,
    Fail,
}

impl RecordStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Waived => "waived",
            Self::Fail => "fail",
        }
    }
}

/// Resolved execution request handed to a [`StepExecutor`].
#[derive(Clone, Debug)]
pub(crate) struct StepExecutionRequest {
    pub(crate) node: DagNode,
    pub(crate) action: StepAction,
    pub(crate) members: Vec<String>,
    pub(crate) all_plan_members: Vec<String>,
    pub(crate) plan_members_raw: Option<String>,
    pub(crate) previous: String,
    pub(crate) planned_head: String,
    pub(crate) perf_base: Option<String>,
    pub(crate) earned_file: Option<String>,
    pub(crate) scope: Option<StepScope>,
}

/// Why a step halted remaining gate execution (`E2` dirty worktree vs `t2` circuit breaker).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum HaltKind {
    #[default]
    None,
    CircuitBreaker,
    DirtyWorktree,
}

impl HaltKind {
    pub(crate) const fn is_halted(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) const fn is_dirty_worktree(self) -> bool {
        matches!(self, Self::DirtyWorktree)
    }
}

/// Result returned by a [`StepExecutor`] for one executed step.
#[derive(Clone, Debug)]
pub(crate) struct RawExecutionResult {
    pub(crate) raw_exit_status: i32,
    pub(crate) effective_status: i32,
    pub(crate) record_status: RecordStatus,
    pub(crate) elapsed_secs: u64,
    pub(crate) failure_class: FailureClass,
    pub(crate) log_path: Option<PathBuf>,
    pub(crate) junit_path: Option<PathBuf>,
    pub(crate) halt_kind: HaltKind,
    pub(crate) breaker_reason: Option<String>,
    pub(crate) record_evidence: Vec<String>,
    pub(crate) ran_test_step: bool,
    pub(crate) interrupted: bool,
}

/// Fatal gate error that immediately aborts the DAG with a specific exit status.
#[derive(Debug)]
pub(crate) struct FatalGateError {
    pub(crate) exit_code: i32,
    pub(crate) message: String,
}

/// Start-only admission decision returned by [`StepExecutor::check_admission`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionDecision {
    Admit,
    Defer,
}

/// Execution seam allowing deterministic unit tests with a fake executor and
/// production process-group execution through `dag_exec::ProcessStepExecutor`.
pub(crate) trait StepExecutor: Send + Sync {
    fn execute(&self, request: &StepExecutionRequest)
    -> Result<RawExecutionResult, FatalGateError>;

    fn record(&self, _node: &DagNode, _result: &RawExecutionResult) -> Result<(), FatalGateError> {
        Ok(())
    }

    fn extra_exclusives(&self, _node: &DagNode) -> Vec<ExclusiveToken> {
        Vec::new()
    }

    fn check_admission(&self, _node: &DagNode, _running_count: usize) -> AdmissionDecision {
        AdmissionDecision::Admit
    }

    fn prepare_request(
        &self,
        _request: &mut StepExecutionRequest,
        _remaining_nodes: &[&str],
        _has_red: bool,
    ) {
    }

    fn cpu_downgrade(&self, _node: &DagNode) -> Option<usize> {
        None
    }

    fn keep_results(&self, _node: &DagNode) {}
    fn terminate_active(&self) {}
    fn stop_signal(&self) -> Option<i32> {
        None
    }
    fn on_non_executed(&self, _outcome: &StepOutcome) {}
    fn on_stage_halted(&self, _from_stage: Stage, _next_stage: Stage, _red_count: usize) {}
}

/// Scheduler runtime configuration.
#[derive(Clone, Debug)]
pub(crate) struct SchedulerConfig {
    pub(crate) total_cpu: usize,
    pub(crate) total_memory_gib: u64,
    pub(crate) fail_fast: bool,
    pub(crate) only: Option<String>,
    pub(crate) plan: Option<KeyValues>,
    pub(crate) plan_header: PlanHeader,
}

impl SchedulerConfig {
    pub(crate) fn new_pool(&self) -> Arc<Mutex<TokenPool>> {
        Arc::new(Mutex::new(TokenPool::new(
            self.total_cpu,
            self.total_memory_gib,
        )))
    }
}

/// Aggregate result of running the step DAG.
#[derive(Clone, Debug)]
pub(crate) struct DagSummary {
    pub(crate) outcomes: Vec<StepOutcome>,
    pub(crate) red: Vec<(String, i32)>,
    pub(crate) first_red_status: Option<i32>,
    pub(crate) halted_reason: Option<String>,
    pub(crate) ran_test_step: bool,
    pub(crate) interrupted_signal: Option<i32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeState {
    Pending,
    Running,
    Done,
}

impl From<anyhow::Error> for FatalGateError {
    fn from(err: anyhow::Error) -> Self {
        Self {
            exit_code: 1,
            message: err.to_string(),
        }
    }
}

fn resolve_plan_for_node(
    node: &DagNode,
    plan: Option<&KeyValues>,
) -> Result<(StepAction, Vec<String>, Option<String>), FatalGateError> {
    let Some(plan) = plan else {
        return Ok((StepAction::Run, Vec::new(), None));
    };
    let action_raw = plan
        .require(&format!("{}.action", node.name))
        .map_err(FatalGateError::from)?;
    let why_key = format!("{}.why", node.name);
    match action_raw {
        "reuse" => Ok((
            StepAction::Reuse,
            Vec::new(),
            Some(
                plan.require(&why_key)
                    .map_err(FatalGateError::from)?
                    .to_owned(),
            ),
        )),
        "covered" => Ok((
            StepAction::Covered,
            Vec::new(),
            Some(
                plan.require(&why_key)
                    .map_err(FatalGateError::from)?
                    .to_owned(),
            ),
        )),
        "left" => Ok((
            StepAction::Left,
            Vec::new(),
            Some(
                plan.require(&why_key)
                    .map_err(FatalGateError::from)?
                    .to_owned(),
            ),
        )),
        "not-reached" => Ok((
            StepAction::NotReached,
            Vec::new(),
            Some(
                plan.require(&why_key)
                    .map_err(FatalGateError::from)?
                    .to_owned(),
            ),
        )),
        "red" => Ok((
            StepAction::RedElsewhere,
            Vec::new(),
            Some(
                plan.require(&why_key)
                    .map_err(FatalGateError::from)?
                    .to_owned(),
            ),
        )),
        "run" => Ok((StepAction::Run, Vec::new(), None)),
        "part" => resolve_part_members(node, plan),
        other => Err(FatalGateError {
            exit_code: 1,
            message: format!(
                "the plan's action for {} is {other}, not run, part, reuse, covered, left, not-reached or red",
                node.name
            ),
        }),
    }
}

fn resolve_part_members(
    node: &DagNode,
    plan: &KeyValues,
) -> Result<(StepAction, Vec<String>, Option<String>), FatalGateError> {
    if !Step::from_name(&node.name).is_some_and(Step::per_member) {
        return Err(FatalGateError {
            exit_code: 1,
            message: format!(
                "the plan runs a part of {}, which runs no member's tests",
                node.name
            ),
        });
    }
    let listed = plan
        .require(&format!("{}.members", node.name))
        .map_err(FatalGateError::from)?;
    let mut members = Vec::new();
    if node.name == "stress" {
        members.extend(listed.split_whitespace().map(str::to_owned));
    } else {
        let unowned = plan.require("unowned").map_err(FatalGateError::from)?;
        members = expand_plan_members(listed, unowned);
    }
    Ok((StepAction::Part, members, None))
}

fn expand_plan_members(listed: &str, unowned: &str) -> Vec<String> {
    let mut members = Vec::new();
    for member in listed.split_whitespace() {
        if member == "-" {
            continue;
        }
        if member == ":unowned" {
            if unowned != "-" {
                members.extend(unowned.split_whitespace().map(str::to_owned));
            }
        } else {
            members.push(member.to_owned());
        }
    }
    members
}

fn parse_plan_words(raw: &str) -> Vec<String> {
    raw.split_whitespace()
        .filter(|word| *word != "-")
        .map(str::to_owned)
        .collect()
}

pub(super) fn parse_step_scope(step_name: &str, plan: &KeyValues) -> Option<StepScope> {
    let ancestor = plan.optional(&format!("{step_name}.scope.ancestor"))?;
    if !is_valid_commit_sha(ancestor) {
        return None;
    }
    let ancestor_at: u64 = plan
        .optional(&format!("{step_name}.scope.ancestor_at"))?
        .parse()
        .ok()?;
    let kind = match step_name {
        "cross-compile" => {
            let packages: BTreeSet<String> =
                parse_plan_words(plan.optional("cross-compile.scope.packages")?)
                    .into_iter()
                    .collect();
            if packages.is_empty() {
                return None;
            }
            let features = plan
                .optional("cross-compile.scope.features")
                .map(parse_plan_words)
                .unwrap_or_default();
            let skip_benches_examples =
                plan.optional("cross-compile.scope.skip_benches_examples") == Some("true");
            StepScopeKind::CrossCompile {
                packages,
                features,
                skip_benches_examples,
            }
        }
        "lint" => {
            let clippy_mode = plan.optional("lint.scope.clippy_mode")?;
            let clippy_crates = match clippy_mode {
                "workspace" => None,
                "skip" => Some(BTreeSet::new()),
                "crates" => {
                    let crates: BTreeSet<String> =
                        parse_plan_words(plan.optional("lint.scope.clippy_crates")?)
                            .into_iter()
                            .collect();
                    if crates.is_empty() {
                        return None;
                    }
                    Some(crates)
                }
                _ => return None,
            };
            let clippy_features = plan
                .optional("lint.scope.clippy_features")
                .map(parse_plan_words)
                .unwrap_or_default();
            let skip_clippy_excluded =
                plan.optional("lint.scope.skip_clippy_excluded") == Some("true");
            let skip_codegen = plan.optional("lint.scope.skip_codegen") == Some("true");
            let skip_compat = plan.optional("lint.scope.skip_compat") == Some("true");
            StepScopeKind::Lint {
                clippy_crates,
                clippy_features,
                skip_clippy_excluded,
                skip_codegen,
                skip_compat,
            }
        }
        _ => return None,
    };
    Some(StepScope {
        ancestor: ancestor.to_owned(),
        ancestor_at,
        kind,
    })
}

struct SchedulerState<'a> {
    nodes: &'a [DagNode],
    config: &'a SchedulerConfig,
    executor: &'a Arc<dyn StepExecutor>,
    all_plan_members: Vec<String>,
    name_to_idx: BTreeMap<&'a str, usize>,
    pool: Arc<Mutex<TokenPool>>,
    states: Vec<NodeState>,
    held_demands: Vec<Option<(ResourceDemand, Vec<ExclusiveToken>)>>,
    scheduled_actions: Vec<StepAction>,
    outcomes: Vec<Option<StepOutcome>>,
    red: Vec<(String, i32)>,
    first_red_status: Option<i32>,
    halted_reason: Option<String>,
    breaker_tripped: Option<String>,
    dirty_halted: Option<String>,
    ran_test_step: bool,
    running_count: usize,
    deferred_beside: BTreeMap<usize, RawExecutionResult>,
    tx: mpsc::Sender<(usize, Result<RawExecutionResult, FatalGateError>)>,
    rx: mpsc::Receiver<(usize, Result<RawExecutionResult, FatalGateError>)>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl<'a> SchedulerState<'a> {
    fn new(
        nodes: &'a [DagNode],
        config: &'a SchedulerConfig,
        executor: &'a Arc<dyn StepExecutor>,
        pool: Arc<Mutex<TokenPool>>,
    ) -> Self {
        let all_plan_members = config
            .plan
            .as_ref()
            .and_then(|plan| {
                let raw = plan.optional("members")?;
                let unowned = plan.optional("unowned").unwrap_or("-");
                Some(expand_plan_members(raw, unowned))
            })
            .unwrap_or_default();
        let name_to_idx = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.name.as_str(), i))
            .collect();
        let (tx, rx) = mpsc::channel();
        Self {
            nodes,
            config,
            executor,
            all_plan_members,
            name_to_idx,
            pool,
            states: vec![NodeState::Pending; nodes.len()],
            held_demands: vec![None; nodes.len()],
            scheduled_actions: vec![StepAction::Run; nodes.len()],
            outcomes: vec![None; nodes.len()],
            red: Vec::new(),
            first_red_status: None,
            halted_reason: None,
            breaker_tripped: None,
            dirty_halted: None,
            ran_test_step: false,
            running_count: 0,
            deferred_beside: BTreeMap::new(),
            tx,
            rx,
            handles: Vec::new(),
        }
    }

    fn abort_running(&mut self) {
        self.executor.terminate_active();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }

    fn finish_on_signal(&mut self, sig: i32) -> DagSummary {
        self.abort_running();
        while let Ok((idx, res)) = self.rx.try_recv() {
            if let Ok(exec_res) = res
                && !exec_res.interrupted
            {
                self.deferred_beside.insert(idx, exec_res);
            }
        }
        for (idx, exec_res) in std::mem::take(&mut self.deferred_beside) {
            let _ = self.executor.record(&self.nodes[idx], &exec_res);
            self.outcomes[idx] = Some(outcome_from_execution(
                &self.nodes[idx],
                self.scheduled_actions[idx],
                exec_res,
            ));
        }
        self.take_summary(Some(sig))
    }

    fn flush_deferred_beside(&mut self) -> Result<(), FatalGateError> {
        let ready: Vec<(usize, RawExecutionResult)> = std::mem::take(&mut self.deferred_beside)
            .into_iter()
            .collect();
        for (idx, exec_res) in ready {
            self.finalize_completed(idx, exec_res)?;
        }
        Ok(())
    }

    fn apply_cpu_downgrades(&mut self) {
        for i in 0..self.nodes.len() {
            if self.states[i] != NodeState::Running {
                continue;
            }
            let Some(target_cpu) = self.executor.cpu_downgrade(&self.nodes[i]) else {
                continue;
            };
            if let Some((held, _)) = &mut self.held_demands[i] {
                let clamped = target_cpu.clamp(1, held.cpu_tokens);
                if clamped < held.cpu_tokens {
                    let delta = held.cpu_tokens - clamped;
                    held.cpu_tokens = clamped;
                    self.pool
                        .lock()
                        .expect("invariant: token pool lock not poisoned")
                        .release_cpu_tokens(delta);
                }
            }
        }
    }

    fn wait_one_completion(&mut self) -> Result<(), FatalGateError> {
        if let Ok((idx, res)) = self.rx.recv_timeout(Duration::from_millis(25)) {
            self.running_count -= 1;
            let (held, extras) = self.held_demands[idx]
                .take()
                .unwrap_or_else(|| (self.nodes[idx].demand, Vec::new()));
            self.pool
                .lock()
                .expect("invariant: token pool lock not poisoned")
                .release_with_extras(held, &extras);
            self.states[idx] = NodeState::Done;
            let exec_res = res?;
            if exec_res.ran_test_step {
                self.ran_test_step = true;
            }
            if exec_res.interrupted {
                return Ok(());
            }
            if self.nodes[idx].kind == Kind::Beside {
                self.deferred_beside.insert(idx, exec_res);
            } else {
                self.finalize_completed(idx, exec_res)?;
            }
        }
        Ok(())
    }

    fn finalize_completed(
        &mut self,
        idx: usize,
        exec_res: RawExecutionResult,
    ) -> Result<(), FatalGateError> {
        let node = &self.nodes[idx];
        if exec_res.ran_test_step {
            self.ran_test_step = true;
        }
        if exec_res.halt_kind.is_dirty_worktree() {
            let reason = exec_res
                .breaker_reason
                .clone()
                .unwrap_or_else(|| format!("worktree dirtied by {}", node.name));
            if self.dirty_halted.is_none() {
                self.dirty_halted = Some(reason.clone());
                self.halted_reason = Some(reason);
            }
        } else if let Some(reason) = &exec_res.breaker_reason
            && self.breaker_tripped.is_none()
        {
            self.breaker_tripped = Some(reason.clone());
            self.halted_reason = Some(format!(
                "circuit breaker tripped in stage t2-integration after {}",
                node.name
            ));
        }
        self.executor.record(node, &exec_res)?;
        if exec_res.record_status != RecordStatus::Pass && matches!(node.kind, Kind::Step) {
            self.executor.keep_results(node);
        }
        if exec_res.effective_status != 0 {
            self.red
                .push((node.name.clone(), exec_res.effective_status));
            self.first_red_status
                .get_or_insert(exec_res.effective_status);
        }
        self.outcomes[idx] = Some(outcome_from_execution(
            node,
            self.scheduled_actions[idx],
            exec_res,
        ));
        Ok(())
    }

    fn admission_priority(node: &DagNode) -> u8 {
        match (node.kind, node.demand.exclusive) {
            // Critical-path host steps (`docs-site-build`, `t2-suite`, `pre-merge`, etc.)
            // admit ahead of `Kind::Beside` formal steps (`tlc`/`miri`/`loom`) so formal
            // checks never starve `t2-suite` of CPU tokens (`#4379`).
            (Kind::Step, Some(ExclusiveToken::SharedCargoTarget)) => 0,
            (Kind::Step, _) => 1,
            (Kind::Beside, _) => 2,
            (Kind::After, _) => 3,
        }
    }

    fn deps_done(&self, idx: usize) -> bool {
        self.nodes[idx].depends_on.iter().all(|dep| {
            self.name_to_idx
                .get(dep.as_str())
                .is_none_or(|&dep_idx| self.states[dep_idx] == NodeState::Done)
        })
    }

    fn failed_skip_dep(&self, idx: usize) -> Option<&str> {
        self.nodes[idx]
            .skip_if_failed
            .iter()
            .find(|dep| {
                self.name_to_idx.get(dep.as_str()).is_some_and(|&dep_idx| {
                    self.outcomes[dep_idx].as_ref().is_some_and(|outcome| {
                        matches!(
                            outcome.verdict,
                            StepVerdict::Failed
                                | StepVerdict::Halted
                                | StepVerdict::RedElsewhere
                                | StepVerdict::Skipped
                        )
                    })
                })
            })
            .map(String::as_str)
    }

    fn node_expected_to_run(&self, idx: usize) -> bool {
        let node = &self.nodes[idx];
        if node.pre_skipped_reason.is_some() {
            return false;
        }
        if self
            .config
            .only
            .as_deref()
            .is_some_and(|only| node.name != only)
        {
            return false;
        }
        if self.breaker_tripped.is_some() && node.stage == Stage::T2Integration {
            return false;
        }
        if self.failed_skip_dep(idx).is_some() {
            return false;
        }
        if let Some(plan) = self.config.plan.as_ref() {
            let key = format!("{}.action", node.name);
            if let Some(action) = plan.optional(&key)
                && !matches!(action, "run" | "part")
            {
                return false;
            }
        }
        true
    }

    /// Computes additional CPU and memory headroom to reserve for pending heavy
    /// `Kind::Step` critical-path nodes (`t2-suite`, `pre-merge`, `stress`,
    /// `smoke-journeys`, etc.) in `stage` against concurrent `Kind::Beside`
    /// admissions, subtracting compute already held by a running
    /// `SharedCargoTarget` predecessor (`X-29`, `#4529`).
    fn pending_heavy_step_reservation(&self, stage: Stage, pool: &TokenPool) -> (usize, u64) {
        let mut max_heavy_cpu = 0usize;
        let mut max_heavy_mem = 0u64;
        for (idx, node) in self.nodes.iter().enumerate() {
            if self.states[idx] != NodeState::Pending || node.stage != stage {
                continue;
            }
            if !is_heavy_critical_step(node, pool.total_cpu) || !self.node_expected_to_run(idx) {
                continue;
            }
            let (cpu, mem) = pool.effective(node.demand);
            max_heavy_cpu = max_heavy_cpu.max(cpu);
            max_heavy_mem = max_heavy_mem.max(mem);
        }
        if max_heavy_cpu == 0 && max_heavy_mem == 0 {
            return (0, 0);
        }
        let mut held_shared_cpu = 0usize;
        let mut held_shared_mem = 0u64;
        for (idx, held_slot) in self.held_demands.iter().enumerate() {
            if self.states[idx] != NodeState::Running {
                continue;
            }
            if let Some((held, extras)) = held_slot
                && (held.exclusive == Some(ExclusiveToken::SharedCargoTarget)
                    || extras.contains(&ExclusiveToken::SharedCargoTarget))
            {
                held_shared_cpu = held_shared_cpu.saturating_add(held.cpu_tokens);
                held_shared_mem = held_shared_mem.saturating_add(held.memory_gib_tokens);
            }
        }
        (
            max_heavy_cpu.saturating_sub(held_shared_cpu),
            max_heavy_mem.saturating_sub(held_shared_mem),
        )
    }

    fn resolve_non_executing_candidate(&mut self, i: usize) -> Result<bool, FatalGateError> {
        if let Some(reason) = self.nodes[i].pre_skipped_reason.clone() {
            self.record_non_executed(
                i,
                StepAction::Skipped,
                StepVerdict::Skipped,
                FailureClass::None,
                false,
                Some(reason),
            );
            return Ok(true);
        }
        if let Some(failed_dep) = self.failed_skip_dep(i).map(str::to_owned) {
            let reason = format!("skipped because {failed_dep} did not pass");
            self.record_non_executed(
                i,
                StepAction::Skipped,
                StepVerdict::Skipped,
                FailureClass::None,
                false,
                Some(reason),
            );
            return Ok(true);
        }
        if let Some(only) = &self.config.only
            && self.nodes[i].name != *only
        {
            self.record_non_executed(
                i,
                StepAction::OnlyFiltered,
                StepVerdict::Skipped,
                FailureClass::None,
                false,
                Some(format!("this job runs {only} alone")),
            );
            return Ok(true);
        }
        if let Some(reason) = self.breaker_tripped.clone()
            && self.nodes[i].stage == Stage::T2Integration
        {
            self.record_non_executed(
                i,
                StepAction::Skipped,
                StepVerdict::Skipped,
                FailureClass::CircuitBreakerHalted,
                true,
                Some(reason),
            );
            return Ok(true);
        }
        let (action, _members, why) =
            resolve_plan_for_node(&self.nodes[i], self.config.plan.as_ref())?;
        Ok(self.handle_non_running_plan_action(i, action, why))
    }

    fn admit_ready_in_stage(&mut self, stage: Stage) -> Result<StageAdmission, FatalGateError> {
        let mut admission = StageAdmission::default();

        // First drain ready non-executing nodes (`Reuse`/`Skipped`/`NotReached`/etc.)
        // to a fixed point so unblocked critical-path steps become ready immediately
        // and stale reservations release before admitting runnable `Beside` nodes.
        loop {
            let mut resolved_any = false;
            let mut candidates: Vec<usize> = (0..self.nodes.len())
                .filter(|&i| {
                    self.states[i] == NodeState::Pending
                        && self.nodes[i].stage == stage
                        && self.deps_done(i)
                })
                .collect();
            candidates.sort_by_key(|&i| Self::admission_priority(&self.nodes[i]));
            for i in candidates {
                if self.states[i] != NodeState::Pending || !self.deps_done(i) {
                    continue;
                }
                if self.resolve_non_executing_candidate(i)? {
                    admission.admitted_any = true;
                    resolved_any = true;
                }
            }
            if !resolved_any {
                break;
            }
        }

        let mut candidates: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| {
                self.states[i] == NodeState::Pending
                    && self.nodes[i].stage == stage
                    && self.deps_done(i)
            })
            .collect();
        candidates.sort_by_key(|&i| Self::admission_priority(&self.nodes[i]));
        for i in candidates {
            let (action, members, why) =
                resolve_plan_for_node(&self.nodes[i], self.config.plan.as_ref())?;
            if self.handle_non_running_plan_action(i, action, why) {
                admission.admitted_any = true;
                continue;
            }
            match self.try_admit_node(
                i,
                action,
                members,
                admission.admitted_any,
                admission.deferred_any,
            ) {
                NodeAdmission::Admitted => admission.admitted_any = true,
                NodeAdmission::Deferred => admission.deferred_any = true,
                NodeAdmission::ContendedOnPool => admission.contended_on_pool = true,
                NodeAdmission::Blocked => {}
            }
        }
        Ok(admission)
    }

    fn effective_reservation(
        &self,
        idx: usize,
        pool: &TokenPool,
        admitted_any: bool,
        deferred_any: bool,
    ) -> (usize, u64) {
        if self.nodes[idx].kind == Kind::Beside
            && !(self.running_count == 0
                && !pool.has_used_compute()
                && !admitted_any
                && !deferred_any)
        {
            self.pending_heavy_step_reservation(self.nodes[idx].stage, pool)
        } else {
            (0, 0)
        }
    }

    fn try_admit_node(
        &mut self,
        idx: usize,
        action: StepAction,
        members: Vec<String>,
        admitted_any: bool,
        deferred_any: bool,
    ) -> NodeAdmission {
        let extras = self.executor.extra_exclusives(&self.nodes[idx]);
        let precheck = {
            let pool = self
                .pool
                .lock()
                .expect("invariant: token pool lock not poisoned");
            let (reserve_cpu, reserve_mem) =
                self.effective_reservation(idx, &pool, admitted_any, deferred_any);
            if pool.can_acquire_with_reservation(
                self.nodes[idx].demand,
                &extras,
                reserve_cpu,
                reserve_mem,
            ) {
                None
            } else if pool.has_used_compute() {
                Some(NodeAdmission::ContendedOnPool)
            } else {
                Some(NodeAdmission::Blocked)
            }
        };
        if let Some(rejection) = precheck {
            return rejection;
        }
        if self
            .executor
            .check_admission(&self.nodes[idx], self.running_count)
            == AdmissionDecision::Defer
        {
            return NodeAdmission::Deferred;
        }
        let held = {
            let mut pool = self
                .pool
                .lock()
                .expect("invariant: token pool lock not poisoned");
            let (reserve_cpu, reserve_mem) =
                self.effective_reservation(idx, &pool, admitted_any, deferred_any);
            if !pool.can_acquire_with_reservation(
                self.nodes[idx].demand,
                &extras,
                reserve_cpu,
                reserve_mem,
            ) {
                return if pool.has_used_compute() {
                    NodeAdmission::ContendedOnPool
                } else {
                    NodeAdmission::Blocked
                };
            }
            pool.acquire_with_extras(self.nodes[idx].demand, &extras);
            let (cpu, mem) = pool.effective(self.nodes[idx].demand);
            ResourceDemand {
                cpu_tokens: cpu,
                memory_gib_tokens: mem,
                exclusive: self.nodes[idx].demand.exclusive,
            }
        };
        self.held_demands[idx] = Some((held, extras));
        self.spawn_step(idx, action, members);
        NodeAdmission::Admitted
    }

    fn handle_non_running_plan_action(
        &mut self,
        idx: usize,
        action: StepAction,
        why: Option<String>,
    ) -> bool {
        match action {
            StepAction::Reuse => {
                self.record_non_executed(
                    idx,
                    action,
                    StepVerdict::Reused,
                    FailureClass::None,
                    false,
                    why,
                );
                true
            }
            StepAction::Covered => {
                self.record_non_executed(
                    idx,
                    action,
                    StepVerdict::Covered,
                    FailureClass::None,
                    false,
                    why,
                );
                true
            }
            StepAction::Left => {
                self.record_non_executed(
                    idx,
                    action,
                    StepVerdict::Left,
                    FailureClass::None,
                    false,
                    why,
                );
                true
            }
            StepAction::NotReached => {
                self.record_non_executed(
                    idx,
                    action,
                    StepVerdict::Skipped,
                    FailureClass::None,
                    false,
                    why,
                );
                true
            }
            StepAction::RedElsewhere => {
                let label = match &why {
                    Some(w) => format!("{} ({w})", self.nodes[idx].name),
                    None => self.nodes[idx].name.clone(),
                };
                self.red.push((label, 1));
                self.first_red_status.get_or_insert(1);
                self.states[idx] = NodeState::Done;
                let outcome = StepOutcome {
                    step: self.nodes[idx].name.clone(),
                    stage: self.nodes[idx].stage,
                    action,
                    raw_exit_status: Some(1),
                    verdict: StepVerdict::RedElsewhere,
                    elapsed_secs: 0,
                    failure_class: FailureClass::RedElsewhere,
                    log_path: None,
                    junit_path: self.nodes[idx].junit_path.clone(),
                    halted: false,
                    reason: why,
                };
                self.executor.on_non_executed(&outcome);
                self.outcomes[idx] = Some(outcome);
                true
            }
            StepAction::Run | StepAction::Part => false,
            StepAction::OnlyFiltered | StepAction::Skipped => unreachable!(),
        }
    }

    fn record_non_executed(
        &mut self,
        idx: usize,
        action: StepAction,
        verdict: StepVerdict,
        failure_class: FailureClass,
        halted: bool,
        reason: Option<String>,
    ) {
        self.states[idx] = NodeState::Done;
        let outcome = StepOutcome {
            step: self.nodes[idx].name.clone(),
            stage: self.nodes[idx].stage,
            action,
            raw_exit_status: None,
            verdict,
            elapsed_secs: 0,
            failure_class,
            log_path: None,
            junit_path: self.nodes[idx].junit_path.clone(),
            halted,
            reason,
        };
        self.executor.on_non_executed(&outcome);
        self.outcomes[idx] = Some(outcome);
    }

    fn spawn_step(&mut self, idx: usize, action: StepAction, members: Vec<String>) {
        self.scheduled_actions[idx] = action;
        self.states[idx] = NodeState::Running;
        self.running_count += 1;
        let plan_members_raw = self.config.plan.as_ref().and_then(|plan| match action {
            StepAction::Part => plan
                .optional(&format!("{}.members", self.nodes[idx].name))
                .map(str::to_owned),
            StepAction::Run => plan.optional("members").map(str::to_owned),
            _ => None,
        });
        let scope = if action == StepAction::Run {
            self.config
                .plan
                .as_ref()
                .and_then(|plan| parse_step_scope(&self.nodes[idx].name, plan))
        } else {
            None
        };
        let mut request = StepExecutionRequest {
            node: self.nodes[idx].clone(),
            action,
            members,
            all_plan_members: self.all_plan_members.clone(),
            plan_members_raw,
            previous: self.config.plan_header.previous.clone(),
            planned_head: self.config.plan_header.planned_head.clone(),
            perf_base: self.config.plan_header.perf_base.clone(),
            earned_file: self.config.plan_header.earned_file.clone(),
            scope,
        };
        let remaining_nodes: Vec<&str> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| self.states[*i] != NodeState::Done)
            .map(|(_, n)| n.name.as_str())
            .collect();
        self.executor
            .prepare_request(&mut request, &remaining_nodes, !self.red.is_empty());
        let exec = Arc::clone(self.executor);
        let tx = self.tx.clone();
        self.handles.push(std::thread::spawn(move || {
            let result = exec.execute(&request);
            let _ = tx.send((idx, result));
        }));
    }

    fn halt_remaining_stages(&mut self, prev_stage: Stage, next_stage: Stage) {
        self.halted_reason = Some(format!(
            "halted after stage {} before {}",
            prev_stage.name(),
            next_stage.name()
        ));
        self.executor
            .on_stage_halted(prev_stage, next_stage, self.red.len());
        for (i, node) in self.nodes.iter().enumerate() {
            if self.states[i] == NodeState::Pending {
                self.states[i] = NodeState::Done;
                self.outcomes[i] = Some(StepOutcome {
                    step: node.name.clone(),
                    stage: node.stage,
                    action: StepAction::Skipped,
                    raw_exit_status: None,
                    verdict: StepVerdict::Halted,
                    elapsed_secs: 0,
                    failure_class: FailureClass::None,
                    log_path: None,
                    junit_path: node.junit_path.clone(),
                    halted: true,
                    reason: self.halted_reason.clone(),
                });
            }
        }
    }

    fn take_summary(&mut self, interrupted_signal: Option<i32>) -> DagSummary {
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
        DagSummary {
            outcomes: std::mem::take(&mut self.outcomes)
                .into_iter()
                .flatten()
                .collect(),
            red: std::mem::take(&mut self.red),
            first_red_status: self.first_red_status,
            halted_reason: self.halted_reason.take(),
            ran_test_step: self.ran_test_step,
            interrupted_signal,
        }
    }

    fn run(mut self) -> Result<DagSummary, FatalGateError> {
        let mut active_stage: Option<Stage> = None;

        loop {
            if let Some(sig) = self.executor.stop_signal() {
                return Ok(self.finish_on_signal(sig));
            }

            if self.dirty_halted.is_some() {
                if self.running_count > 0 {
                    if let Err(fatal) = self.wait_one_completion() {
                        self.abort_running();
                        return Err(fatal);
                    }
                    continue;
                }
                if let Err(fatal) = self.flush_deferred_beside() {
                    self.abort_running();
                    return Err(fatal);
                }
                break;
            }

            let next_stage = self
                .nodes
                .iter()
                .enumerate()
                .filter(|(i, _)| self.states[*i] != NodeState::Done)
                .map(|(_, n)| n.stage)
                .min();

            let Some(stage) = next_stage else {
                if let Err(fatal) = self.flush_deferred_beside() {
                    self.abort_running();
                    return Err(fatal);
                }
                break;
            };

            if let Some(prev_stage) = active_stage
                && stage != prev_stage
            {
                if self.running_count > 0 {
                    if let Err(fatal) = self.wait_one_completion() {
                        self.abort_running();
                        return Err(fatal);
                    }
                    continue;
                }
                if let Err(fatal) = self.flush_deferred_beside() {
                    self.abort_running();
                    return Err(fatal);
                }
                if self.config.fail_fast && !self.red.is_empty() {
                    self.halt_remaining_stages(prev_stage, stage);
                    break;
                }
            }
            active_stage = Some(stage);

            let only_after_left = self
                .nodes
                .iter()
                .enumerate()
                .filter(|(i, n)| n.stage == stage && self.states[*i] != NodeState::Done)
                .all(|(_, n)| n.kind == Kind::After);
            if only_after_left
                && self.running_count == 0
                && !self.deferred_beside.is_empty()
                && let Err(fatal) = self.flush_deferred_beside()
            {
                self.abort_running();
                return Err(fatal);
            }

            self.apply_cpu_downgrades();

            let admission = match self.admit_ready_in_stage(stage) {
                Ok(admission) => admission,
                Err(fatal) => {
                    self.abort_running();
                    return Err(fatal);
                }
            };

            if self.running_count > 0 {
                if let Err(fatal) = self.wait_one_completion() {
                    self.abort_running();
                    return Err(fatal);
                }
            } else if !admission.admitted_any
                && let Err(fatal) = self.handle_idle_unadmitted(admission)
            {
                self.abort_running();
                return Err(fatal);
            }
        }

        Ok(self.take_summary(None))
    }

    fn handle_idle_unadmitted(&self, admission: StageAdmission) -> Result<(), FatalGateError> {
        let pool_busy = self
            .pool
            .lock()
            .expect("invariant: token pool lock not poisoned")
            .has_used_compute();
        if admission.deferred_any || pool_busy {
            std::thread::sleep(Duration::from_millis(25));
            return Ok(());
        }
        if admission.contended_on_pool {
            // A sibling held compute on the shared pool during
            // `admit_ready_in_stage` and released it before the
            // `pool_busy` check above; re-attempt immediately instead
            // of declaring a false deadlock.
            return Ok(());
        }
        Err(FatalGateError {
            exit_code: 1,
            message: "gate step DAG deadlocked: no pending step could be admitted".to_owned(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct StageAdmission {
    admitted_any: bool,
    deferred_any: bool,
    contended_on_pool: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeAdmission {
    Admitted,
    Deferred,
    ContendedOnPool,
    Blocked,
}

fn outcome_from_execution(
    node: &DagNode,
    action: StepAction,
    exec_res: RawExecutionResult,
) -> StepOutcome {
    let halted = exec_res.halt_kind.is_halted();
    let verdict = if exec_res.effective_status == 0 {
        StepVerdict::Passed
    } else if halted {
        StepVerdict::Halted
    } else {
        StepVerdict::Failed
    };
    StepOutcome {
        step: node.name.clone(),
        stage: node.stage,
        action,
        raw_exit_status: Some(exec_res.raw_exit_status),
        verdict,
        elapsed_secs: exec_res.elapsed_secs,
        failure_class: exec_res.failure_class,
        log_path: exec_res.log_path,
        junit_path: exec_res.junit_path.or_else(|| node.junit_path.clone()),
        halted,
        reason: exec_res.breaker_reason,
    }
}

/// Schedules and executes `nodes` under a fresh resource-token pool sized from
/// `config`.
#[cfg(test)]
pub(crate) fn schedule_dag(
    nodes: &[DagNode],
    config: &SchedulerConfig,
    executor: &Arc<dyn StepExecutor>,
) -> Result<DagSummary, FatalGateError> {
    schedule_dag_with_pool(nodes, config, executor, config.new_pool())
}

/// Schedules and executes `nodes` under a caller-supplied shared
/// [`TokenPool`], preserving ordered stages, predecessor edges, exclusive
/// barriers, fail-fast, circuit breaker halting, `GOODFETCH_GATE_ONLY`, and
/// clean `SIGTERM`/`SIGINT` teardown.
pub(crate) fn schedule_dag_with_pool(
    nodes: &[DagNode],
    config: &SchedulerConfig,
    executor: &Arc<dyn StepExecutor>,
    pool: Arc<Mutex<TokenPool>>,
) -> Result<DagSummary, FatalGateError> {
    SchedulerState::new(nodes, config, executor, pool).run()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::{
        DagNode, ExclusiveToken, FailureClass, FatalGateError, HaltKind, KeyValues, ListedStep,
        PlanHeader, RawExecutionResult, RecordStatus, ResourceDemand, SchedulerConfig, StepAction,
        StepExecutionRequest, StepExecutor, StepOutcome, StepVerdict, TokenPool, build_dag,
        build_non_rust_dag, derive_runner_grants, parse_listing, schedule_dag,
        schedule_dag_with_pool, step_demand,
    };
    use crate::gate::steps::{Kind, Stage};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct FakeExecutor {
        delay_ms: u64,
        fail_steps: BTreeMap<String, i32>,
        trip_breaker_on: BTreeSet<String>,
        active_cpu: AtomicUsize,
        peak_cpu: AtomicUsize,
        active_mem: AtomicUsize,
        peak_mem: AtomicUsize,
        active_shared_target: AtomicUsize,
        peak_shared_target: AtomicUsize,
        active_total: AtomicUsize,
        peak_total: AtomicUsize,
        playwright_active: AtomicUsize,
        vitest_active: AtomicUsize,
        windows_overlap_detected: AtomicBool,
        playwright_overlap_detected: AtomicBool,
        docs_check_vitest_overlap_detected: AtomicBool,
        started_order: Mutex<Vec<String>>,
        completed: Mutex<Vec<String>>,
        recorded: Mutex<Vec<String>>,
        envs: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
    }

    impl FakeExecutor {
        fn new(delay_ms: u64) -> Self {
            Self {
                delay_ms,
                fail_steps: BTreeMap::new(),
                trip_breaker_on: BTreeSet::new(),
                active_cpu: AtomicUsize::new(0),
                peak_cpu: AtomicUsize::new(0),
                active_mem: AtomicUsize::new(0),
                peak_mem: AtomicUsize::new(0),
                active_shared_target: AtomicUsize::new(0),
                peak_shared_target: AtomicUsize::new(0),
                active_total: AtomicUsize::new(0),
                peak_total: AtomicUsize::new(0),
                playwright_active: AtomicUsize::new(0),
                vitest_active: AtomicUsize::new(0),
                windows_overlap_detected: AtomicBool::new(false),
                playwright_overlap_detected: AtomicBool::new(false),
                docs_check_vitest_overlap_detected: AtomicBool::new(false),
                started_order: Mutex::new(Vec::new()),
                completed: Mutex::new(Vec::new()),
                recorded: Mutex::new(Vec::new()),
                envs: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl StepExecutor for FakeExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, super::FatalGateError> {
            let demand = request.node.demand;
            let cpu = self
                .active_cpu
                .fetch_add(demand.cpu_tokens, Ordering::SeqCst)
                + demand.cpu_tokens;
            self.peak_cpu.fetch_max(cpu, Ordering::SeqCst);

            let mem_add = usize::try_from(demand.memory_gib_tokens).unwrap_or(0);
            let mem = self.active_mem.fetch_add(mem_add, Ordering::SeqCst) + mem_add;
            self.peak_mem.fetch_max(mem, Ordering::SeqCst);

            if demand.exclusive == Some(ExclusiveToken::SharedCargoTarget) {
                let st = self.active_shared_target.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_shared_target.fetch_max(st, Ordering::SeqCst);
            }
            let tot = self.active_total.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_total.fetch_max(tot, Ordering::SeqCst);
            if demand.exclusive == Some(ExclusiveToken::ExclusiveHost) && tot > 1 {
                self.windows_overlap_detected.store(true, Ordering::SeqCst);
            }
            if request.node.name == "playwright" {
                self.playwright_active.fetch_add(1, Ordering::SeqCst);
                if tot > 1 {
                    self.playwright_overlap_detected
                        .store(true, Ordering::SeqCst);
                }
            } else if self.playwright_active.load(Ordering::SeqCst) > 0 {
                self.playwright_overlap_detected
                    .store(true, Ordering::SeqCst);
            }
            if request.node.name == "vitest" {
                self.vitest_active.fetch_add(1, Ordering::SeqCst);
            }
            if request.node.name == "docs-samples-check"
                && self.vitest_active.load(Ordering::SeqCst) > 0
            {
                self.docs_check_vitest_overlap_detected
                    .store(true, Ordering::SeqCst);
            }
            self.envs.lock().unwrap().insert(
                request.node.name.clone(),
                request.node.env_overrides.iter().cloned().collect(),
            );
            self.started_order
                .lock()
                .unwrap()
                .push(request.node.name.clone());

            std::thread::sleep(Duration::from_millis(self.delay_ms));

            if request.node.name == "vitest" {
                self.vitest_active.fetch_sub(1, Ordering::SeqCst);
            }
            if request.node.name == "playwright" {
                self.playwright_active.fetch_sub(1, Ordering::SeqCst);
            }
            self.active_total.fetch_sub(1, Ordering::SeqCst);
            if demand.exclusive == Some(ExclusiveToken::SharedCargoTarget) {
                self.active_shared_target.fetch_sub(1, Ordering::SeqCst);
            }
            self.active_mem.fetch_sub(mem_add, Ordering::SeqCst);
            self.active_cpu
                .fetch_sub(demand.cpu_tokens, Ordering::SeqCst);
            self.completed
                .lock()
                .unwrap()
                .push(request.node.name.clone());

            Ok(self.build_result(request))
        }

        fn record(
            &self,
            node: &DagNode,
            _result: &RawExecutionResult,
        ) -> Result<(), super::FatalGateError> {
            self.recorded.lock().unwrap().push(node.name.clone());
            Ok(())
        }
    }

    impl FakeExecutor {
        fn build_result(&self, request: &StepExecutionRequest) -> RawExecutionResult {
            let status = self
                .fail_steps
                .get(&request.node.name)
                .copied()
                .unwrap_or(0);
            let breaker = self
                .trip_breaker_on
                .contains(&request.node.name)
                .then(|| format!("circuit breaker tripped after {}", request.node.name));
            let record_status = if status == 0 {
                RecordStatus::Pass
            } else {
                RecordStatus::Fail
            };
            let halt_kind = if breaker.is_some() {
                HaltKind::CircuitBreaker
            } else {
                HaltKind::None
            };
            RawExecutionResult {
                raw_exit_status: status,
                effective_status: status,
                record_status,
                elapsed_secs: 0,
                failure_class: if status == 0 {
                    FailureClass::None
                } else if breaker.is_some() {
                    FailureClass::CircuitBreakerHalted
                } else {
                    FailureClass::StepFailed
                },
                log_path: Some(PathBuf::from(format!(
                    "target/t2-logs/{}.log",
                    request.node.name
                ))),
                junit_path: request.node.junit_path.clone(),
                halt_kind,
                breaker_reason: breaker,
                record_evidence: Vec::new(),
                ran_test_step: false,
                interrupted: false,
            }
        }
    }

    fn sample_entries() -> Vec<ListedStep> {
        vec![
            ListedStep {
                name: "dco".to_owned(),
                kind: Kind::Step,
                stage: Stage::PreFilter,
                just: vec!["dco".to_owned()],
            },
            ListedStep {
                name: "cross-compile".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["cross-compile".to_owned()],
            },
            ListedStep {
                name: "lint".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["lint".to_owned()],
            },
            ListedStep {
                name: "perf".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["perf".to_owned()],
            },
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "loom".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["loom".to_owned()],
            },
            ListedStep {
                name: "pre-merge".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec![
                    "_suite".to_owned(),
                    "pre-merge".to_owned(),
                    "all".to_owned(),
                ],
            },
            ListedStep {
                name: "kennel".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_kennel".to_owned(), "all".to_owned()],
            },
            ListedStep {
                name: "windows".to_owned(),
                kind: Kind::After,
                stage: Stage::T2Integration,
                just: vec!["windows".to_owned()],
            },
        ]
    }

    #[test]
    fn scheduler_respects_cpu_memory_shared_target_and_exclusive_windows_barrier() {
        let nodes = build_dag(&sample_entries(), 12, 45);
        let fake = Arc::new(FakeExecutor::new(15));
        let config = SchedulerConfig {
            total_cpu: 12,
            total_memory_gib: 45,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };

        let exec: Arc<dyn StepExecutor> = Arc::clone(&fake) as Arc<dyn StepExecutor>;
        let summary = schedule_dag(&nodes, &config, &exec).expect("dag succeeds");
        assert_eq!(summary.red, []);
        assert!(
            fake.peak_cpu.load(Ordering::SeqCst) <= 12,
            "peak cpu {} exceeded 12",
            fake.peak_cpu.load(Ordering::SeqCst)
        );
        assert!(
            fake.peak_mem.load(Ordering::SeqCst) <= 45,
            "peak mem {} exceeded 45",
            fake.peak_mem.load(Ordering::SeqCst)
        );
        assert_eq!(
            fake.peak_shared_target.load(Ordering::SeqCst),
            1,
            "shared target steps (pre-merge, kennel) must never overlap"
        );
        assert!(
            !fake.windows_overlap_detected.load(Ordering::SeqCst),
            "windows must run alone after every other step"
        );
        let started = fake.started_order.lock().unwrap();
        assert_eq!(started.last().map(String::as_str), Some("windows"));
        let pm_pos = started.iter().position(|s| s == "pre-merge").unwrap();
        let kennel_pos = started.iter().position(|s| s == "kennel").unwrap();
        assert!(pm_pos < kennel_pos, "kennel must follow pre-merge");
    }

    #[test]
    fn typed_step_outcomes_capture_every_plan_and_execution_state() {
        let entries = vec![
            ListedStep {
                name: "dco".to_owned(),
                kind: Kind::Step,
                stage: Stage::PreFilter,
                just: vec!["dco".to_owned()],
            },
            ListedStep {
                name: "lint".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["lint".to_owned()],
            },
            ListedStep {
                name: "counts-fast".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["counts".to_owned(), "--fast".to_owned()],
            },
            ListedStep {
                name: "journeys-tasks".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["journeys-tasks".to_owned(), "--check".to_owned()],
            },
            ListedStep {
                name: "codegen-tests".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["codegen-tests".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned(), "all".to_owned()],
            },
            ListedStep {
                name: "smoke-journeys".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["journeys".to_owned(), "--smoke".to_owned()],
            },
        ];
        let plan_text = "\
previous=abc\n\
head=def\n\
perf.base=-\n\
unowned=-\n\
dco.action=run\n\
lint.action=reuse\nlint.why=earlier run\n\
counts-fast.action=covered\ncounts-fast.why=covered by counts\n\
journeys-tasks.action=left\njourneys-tasks.why=hosted job\n\
codegen-tests.action=red\ncodegen-tests.why=red on hosted\n\
t2-suite.action=run\n\
smoke-journeys.action=run\n";
        let nodes = build_dag(&entries, 12, 45);
        let mut fake = FakeExecutor::new(1);
        fake.fail_steps.insert("t2-suite".to_owned(), 7);
        fake.trip_breaker_on.insert("t2-suite".to_owned());
        let fake = Arc::new(fake);

        let config = SchedulerConfig {
            total_cpu: 12,
            total_memory_gib: 45,
            fail_fast: false,
            only: None,
            plan: Some(KeyValues::parse(plan_text)),
            plan_header: PlanHeader {
                previous: "abc".to_owned(),
                planned_head: "def".to_owned(),
                perf_base: None,
                host_tag: None,
                earned_file: None,
            },
        };
        let exec: Arc<dyn StepExecutor> = Arc::clone(&fake) as Arc<dyn StepExecutor>;
        let summary = schedule_dag(&nodes, &config, &exec).expect("dag finishes");
        let by_name: BTreeMap<&str, &StepOutcome> = summary
            .outcomes
            .iter()
            .map(|o| (o.step.as_str(), o))
            .collect();

        assert_eq!(by_name["dco"].verdict, StepVerdict::Passed);
        assert_eq!(by_name["dco"].action, StepAction::Run);
        assert_eq!(by_name["dco"].raw_exit_status, Some(0));
        assert_eq!(by_name["lint"].verdict, StepVerdict::Reused);
        assert_eq!(by_name["counts-fast"].verdict, StepVerdict::Covered);
        assert_eq!(by_name["journeys-tasks"].verdict, StepVerdict::Left);
        assert_eq!(by_name["codegen-tests"].verdict, StepVerdict::RedElsewhere);
        assert_eq!(by_name["t2-suite"].verdict, StepVerdict::Halted);
        assert_eq!(by_name["t2-suite"].raw_exit_status, Some(7));
        assert!(by_name["t2-suite"].halted);
        assert_eq!(by_name["smoke-journeys"].verdict, StepVerdict::Skipped);
        assert!(by_name["smoke-journeys"].halted);
    }

    #[test]
    fn gate_only_and_stage_fail_fast_behave_as_specified() {
        let nodes = build_dag(&sample_entries(), 12, 45);

        let fake_only = Arc::new(FakeExecutor::new(1));
        let only_cfg = SchedulerConfig {
            total_cpu: 12,
            total_memory_gib: 45,
            fail_fast: true,
            only: Some("lint".to_owned()),
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let exec_only: Arc<dyn StepExecutor> = Arc::clone(&fake_only) as Arc<dyn StepExecutor>;
        let only_summary = schedule_dag(&nodes, &only_cfg, &exec_only).expect("only succeeds");
        assert_eq!(*fake_only.recorded.lock().unwrap(), vec!["lint".to_owned()]);
        assert_eq!(only_summary.red, []);

        // Failure in pre-filter halts before merged quick-and-lint (cross-compile + lint)
        // and t2-integration when stage fail-fast is enabled.
        let mut prefilter_fake = FakeExecutor::new(1);
        prefilter_fake.fail_steps.insert("dco".to_owned(), 2);
        let prefilter_fake = Arc::new(prefilter_fake);
        let ff_cfg = SchedulerConfig {
            total_cpu: 12,
            total_memory_gib: 45,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let prefilter_exec: Arc<dyn StepExecutor> =
            Arc::clone(&prefilter_fake) as Arc<dyn StepExecutor>;
        let pf_summary = schedule_dag(&nodes, &ff_cfg, &prefilter_exec).expect("pf finishes");
        assert_eq!(pf_summary.first_red_status, Some(2));
        assert!(
            !prefilter_fake
                .started_order
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "cross-compile" || s == "lint" || s == "pre-merge"),
            "pre-filter fail-fast must halt before cross-compile, lint, and t2-integration"
        );

        // Failure in cross-compile keeps going through lint (and siblings) in the merged
        // quick-and-lint stage so all compile + lint faults report in one pass, while
        // halting before t2-integration when stage fail-fast is enabled (P8, #4332).
        let rendered_t2 = crate::gate::steps::render(crate::gate::steps::Form::T2);
        let t2_entries = parse_listing(&rendered_t2).expect("parse T2 listing");
        let t2_nodes = build_dag(&t2_entries, 12, 45);
        let mut merged_fake = FakeExecutor::new(1);
        merged_fake.fail_steps.insert("cross-compile".to_owned(), 2);
        merged_fake.fail_steps.insert("lint".to_owned(), 4);
        let merged_fake = Arc::new(merged_fake);
        let merged_exec: Arc<dyn StepExecutor> = Arc::clone(&merged_fake) as Arc<dyn StepExecutor>;
        let ff_summary = schedule_dag(&t2_nodes, &ff_cfg, &merged_exec).expect("ff finishes");
        assert_eq!(ff_summary.first_red_status, Some(2));
        assert_eq!(
            ff_summary.red,
            vec![("cross-compile".to_owned(), 2), ("lint".to_owned(), 4)],
            "merged quick-and-lint stage must surface both cross-compile and lint failures in one pass"
        );
        let started_ff = merged_fake.started_order.lock().unwrap();
        assert!(
            started_ff.iter().any(|s| s == "lint")
                && started_ff.iter().any(|s| s == "counts-fast")
                && started_ff.iter().any(|s| s == "journeys-tasks"),
            "quick-and-lint siblings must keep going after cross-compile fails: {started_ff:?}"
        );
        assert!(
            !started_ff
                .iter()
                .any(|s| s == "t2-suite" || s == "tlc" || s == "smoke-journeys"),
            "stage fail-fast must halt before t2-integration after red merged stage: {started_ff:?}"
        );

        let mut fake_kg = FakeExecutor::new(1);
        fake_kg.fail_steps.insert("cross-compile".to_owned(), 2);
        let fake_kg = Arc::new(fake_kg);
        let kg_cfg = SchedulerConfig {
            fail_fast: false,
            ..ff_cfg
        };
        let exec_kg: Arc<dyn StepExecutor> = Arc::clone(&fake_kg) as Arc<dyn StepExecutor>;
        let kg_summary = schedule_dag(&nodes, &kg_cfg, &exec_kg).expect("kg finishes");
        assert_eq!(kg_summary.first_red_status, Some(2));
        assert!(
            fake_kg
                .started_order
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "windows"),
            "GOODFETCH_GATE_FAIL_FAST=0 must keep going through all stages"
        );
    }

    #[test]
    fn token_pool_clamps_oversized_step_demand_and_releases_cleanly() {
        let mut pool = TokenPool::new(2, 4);
        let big = ResourceDemand {
            cpu_tokens: 16,
            memory_gib_tokens: 32,
            exclusive: None,
        };
        assert!(pool.can_acquire(big));
        pool.acquire(big);
        assert_eq!(pool.used(), (2, 4, 1));
        assert!(!pool.can_acquire(ResourceDemand {
            cpu_tokens: 1,
            memory_gib_tokens: 1,
            exclusive: None,
        }));
        pool.release(big);
        assert_eq!(pool.used(), (0, 0, 0));
    }

    #[test]
    fn non_rust_dag_overlaps_with_playwright_at_twenty_or_more_cores_within_budget() {
        for (cores, mem, expected_pw, expected_vitest, expected_pytest) in [
            (12usize, 45u64, 3usize, 4usize, 4usize),
            (16, 45, 4, 6, 6),
            (20, 45, 5, 7, 7),
            (24, 64, 6, 9, 9),
            (28, 107, 7, 10, 10),
        ] {
            assert!(
                expected_pw + expected_vitest + expected_pytest <= cores,
                "combined overlap grants exceed {cores} cores"
            );
            let nodes = super::build_non_rust_dag(
                "t2",
                cores,
                mem,
                None,
                false,
                &super::NonRustScope::ShuffledAll,
            );
            let fake = Arc::new(FakeExecutor::new(25));
            let config = SchedulerConfig {
                total_cpu: cores,
                total_memory_gib: mem,
                fail_fast: true,
                only: None,
                plan: None,
                plan_header: PlanHeader::default(),
            };
            let exec: Arc<dyn StepExecutor> = Arc::clone(&fake) as Arc<dyn StepExecutor>;
            let summary = schedule_dag(&nodes, &config, &exec).expect("non-rust dag succeeds");
            assert_eq!(summary.red, [], "cores={cores} mem={mem}");
            assert!(
                fake.playwright_overlap_detected.load(Ordering::SeqCst),
                "expected Vitest and pytest to overlap with Playwright at {cores} cores"
            );
            assert_eq!(
                fake.peak_total.load(Ordering::SeqCst),
                3,
                "expected Playwright, Vitest, and pytest to all run concurrently at {cores} cores"
            );
            assert!(
                fake.peak_cpu.load(Ordering::SeqCst) <= cores,
                "peak cpu {} exceeded {cores}",
                fake.peak_cpu.load(Ordering::SeqCst)
            );
            assert!(
                fake.peak_mem.load(Ordering::SeqCst) <= usize::try_from(mem).unwrap(),
                "peak mem {} exceeded {mem}",
                fake.peak_mem.load(Ordering::SeqCst)
            );
            let env_by_node = fake.envs.lock().unwrap();
            assert_eq!(
                env_by_node["playwright"]["GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS"],
                expected_pw.to_string()
            );
            assert_eq!(
                env_by_node["vitest"]["GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS"],
                expected_vitest.to_string()
            );
            assert_eq!(
                env_by_node["pytest"]["GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS"],
                expected_pytest.to_string()
            );
        }
    }

    #[test]
    fn non_rust_dag_respects_tight_ram_token_caps() {
        // Tight RAM container (8 GiB at 24 cores: pw=6 GiB + vitest=5 GiB > 8 GiB)
        // must still respect memory token budget and prevent Playwright overlap.
        let low_ram_nodes =
            super::build_non_rust_dag("t2", 24, 8, None, false, &super::NonRustScope::ShuffledAll);
        let low_ram_fake = Arc::new(FakeExecutor::new(15));
        let low_ram_cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 8,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let low_ram_exec: Arc<dyn StepExecutor> =
            Arc::clone(&low_ram_fake) as Arc<dyn StepExecutor>;
        let low_ram_summary =
            schedule_dag(&low_ram_nodes, &low_ram_cfg, &low_ram_exec).expect("low-ram dag runs");
        assert_eq!(low_ram_summary.red, []);
        assert!(
            low_ram_fake.peak_mem.load(Ordering::SeqCst) <= 8,
            "low-RAM peak mem {} exceeded 8 GiB",
            low_ram_fake.peak_mem.load(Ordering::SeqCst)
        );
        assert!(
            !low_ram_fake
                .playwright_overlap_detected
                .load(Ordering::SeqCst),
            "Playwright must not overlap when combined memory tokens exceed 8 GiB"
        );

        // Medium RAM container (12 GiB at 24 cores: pw=6 + vitest=5 = 11 <= 12,
        // but all 3 = 16 > 12) must cap concurrency to respect 12 GiB.
        let med_ram_nodes =
            super::build_non_rust_dag("t2", 24, 12, None, false, &super::NonRustScope::ShuffledAll);
        let med_ram_fake = Arc::new(FakeExecutor::new(15));
        let med_ram_cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 12,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let med_ram_exec: Arc<dyn StepExecutor> =
            Arc::clone(&med_ram_fake) as Arc<dyn StepExecutor>;
        let med_ram_summary =
            schedule_dag(&med_ram_nodes, &med_ram_cfg, &med_ram_exec).expect("med-ram dag runs");
        assert_eq!(med_ram_summary.red, []);
        assert!(
            med_ram_fake.peak_mem.load(Ordering::SeqCst) <= 12,
            "med-RAM peak mem {} exceeded 12 GiB",
            med_ram_fake.peak_mem.load(Ordering::SeqCst)
        );
        assert!(
            med_ram_fake.peak_total.load(Ordering::SeqCst) <= 2,
            "all 3 runners must not overlap simultaneously at 12 GiB"
        );
    }

    #[test]
    fn non_rust_dag_serializes_at_full_grants_below_twenty_cores() {
        for cores in [8usize, 11] {
            let full = derive_runner_grants(cores, 45);
            let (expected_pw, expected_vitest, expected_pytest) = (
                full.playwright_workers,
                full.vitest_workers,
                full.pytest_workers,
            );
            let nodes = super::build_non_rust_dag(
                "t2",
                cores,
                45,
                None,
                false,
                &super::NonRustScope::ShuffledAll,
            );
            let fake = Arc::new(FakeExecutor::new(15));
            let config = SchedulerConfig {
                total_cpu: cores,
                total_memory_gib: 45,
                fail_fast: true,
                only: None,
                plan: None,
                plan_header: PlanHeader::default(),
            };
            let exec: Arc<dyn StepExecutor> = Arc::clone(&fake) as Arc<dyn StepExecutor>;
            let summary = schedule_dag(&nodes, &config, &exec).expect("serial dag succeeds");
            assert_eq!(summary.red, [], "cores={cores}");
            assert_eq!(
                fake.peak_total.load(Ordering::SeqCst),
                1,
                "non-Rust units must run strictly serially at {cores} cores"
            );
            assert!(
                !fake.playwright_overlap_detected.load(Ordering::SeqCst),
                "Playwright must never overlap below NON_RUST_OVERLAP_MIN_CORES ({cores})"
            );
            assert_eq!(
                *fake.started_order.lock().unwrap(),
                vec!["vitest", "playwright", "pytest", "docs-samples-check"],
                "unexpected serial execution order at {cores} cores"
            );
            let env_by_node = fake.envs.lock().unwrap();
            assert_eq!(
                env_by_node["playwright"]["GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS"],
                expected_pw.to_string()
            );
            assert_eq!(
                env_by_node["vitest"]["GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS"],
                expected_vitest.to_string()
            );
            assert_eq!(
                env_by_node["pytest"]["GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS"],
                expected_pytest.to_string()
            );
        }
    }

    #[test]
    fn non_rust_dag_overlap_boundary_at_twelve_and_eleven_cores() {
        let overlap_grants = super::derive_non_rust_grants(12, 45);
        assert!(overlap_grants.overlap, "12 cores must allow overlap");
        assert!(
            overlap_grants.playwright_workers
                + overlap_grants.vitest_workers
                + overlap_grants.pytest_workers
                <= 12,
            "12-core overlap grants must fit within budget: {overlap_grants:?}"
        );

        let serial_grants = super::derive_non_rust_grants(11, 45);
        assert!(!serial_grants.overlap, "11 cores must remain serial");
    }

    #[test]
    fn non_rust_single_unit_failure_is_isolated_with_junit_and_never_masked() {
        for cores in [11usize, 12, 24] {
            for (failing, exit_code, expected_junit) in [
                ("vitest", 1, "target/junit/vitest.xml"),
                ("playwright", 2, "target/junit/playwright.xml"),
                ("pytest", 3, "target/junit/pytest.xml"),
            ] {
                let nodes = super::build_non_rust_dag(
                    "t2",
                    cores,
                    64,
                    None,
                    false,
                    &super::NonRustScope::ShuffledAll,
                );
                let mut fake = FakeExecutor::new(10);
                fake.fail_steps.insert(failing.to_owned(), exit_code);
                let fake = Arc::new(fake);
                let config = SchedulerConfig {
                    total_cpu: cores,
                    total_memory_gib: 64,
                    fail_fast: true,
                    only: None,
                    plan: None,
                    plan_header: PlanHeader::default(),
                };
                let exec: Arc<dyn StepExecutor> = Arc::clone(&fake) as Arc<dyn StepExecutor>;
                let summary = schedule_dag(&nodes, &config, &exec).expect("dag finishes");
                assert_eq!(
                    summary.red,
                    vec![(failing.to_owned(), exit_code)],
                    "cores={cores} failing={failing}"
                );
                assert_eq!(summary.first_red_status, Some(exit_code));
                let by_name: BTreeMap<&str, &StepOutcome> = summary
                    .outcomes
                    .iter()
                    .map(|o| (o.step.as_str(), o))
                    .collect();
                let failed = by_name[failing];
                assert_eq!(failed.verdict, StepVerdict::Failed);
                assert_eq!(failed.failure_class, FailureClass::StepFailed);
                assert_eq!(failed.raw_exit_status, Some(exit_code));
                assert_eq!(
                    failed.junit_path.as_deref(),
                    Some(std::path::Path::new(expected_junit))
                );
                for sibling in ["vitest", "playwright", "pytest"] {
                    if sibling != failing {
                        assert_eq!(
                            by_name[sibling].verdict,
                            StepVerdict::Passed,
                            "sibling {sibling} must still report Passed independently"
                        );
                        assert_ne!(
                            by_name[sibling].junit_path, failed.junit_path,
                            "sibling JUnit path must remain isolated"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn docs_samples_check_runs_strictly_after_doctests_and_vitest_and_skips_on_failure() {
        let make_nodes = |doctests_failed: bool| {
            let mut nodes = vec![DagNode {
                name: "rust-doctests".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["test".to_owned(), "t2".to_owned(), "crate-a".to_owned()],
                depends_on: Vec::new(),
                skip_if_failed: Vec::new(),
                pre_skipped_reason: None,
                env_overrides: Vec::new(),
                junit_path: None,
                demand: ResourceDemand {
                    cpu_tokens: 8,
                    memory_gib_tokens: 4,
                    exclusive: Some(ExclusiveToken::SharedCargoTarget),
                },
            }];
            nodes.extend(super::build_non_rust_dag(
                "t2",
                24,
                64,
                Some("rust-doctests"),
                doctests_failed,
                &super::NonRustScope::ShuffledAll,
            ));
            nodes
        };

        // Green path: docs-samples-check runs after rust-doctests, vitest, playwright, pytest,
        // and never overlaps with vitest.
        let fake = Arc::new(FakeExecutor::new(15));
        let cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 64,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let exec: Arc<dyn StepExecutor> = Arc::clone(&fake) as Arc<dyn StepExecutor>;
        let summary = schedule_dag(&make_nodes(false), &cfg, &exec).expect("dag succeeds");
        assert_eq!(summary.red, []);
        assert!(
            !fake
                .docs_check_vitest_overlap_detected
                .load(Ordering::SeqCst),
            "docs-samples-check must never run concurrently with Vitest"
        );
        let completed = fake.completed.lock().unwrap();
        let pos = |name: &str| completed.iter().position(|s| s == name).unwrap();
        assert!(pos("rust-doctests") < pos("docs-samples-check"));
        assert!(pos("vitest") < pos("docs-samples-check"));
        assert!(pos("playwright") < pos("docs-samples-check"));
        assert!(pos("pytest") < pos("docs-samples-check"));

        // Vitest failure skips docs-samples-check.
        let mut vitest_red = FakeExecutor::new(5);
        vitest_red.fail_steps.insert("vitest".to_owned(), 1);
        let vitest_red = Arc::new(vitest_red);
        let vitest_exec: Arc<dyn StepExecutor> = Arc::clone(&vitest_red) as Arc<dyn StepExecutor>;
        let vr_summary =
            schedule_dag(&make_nodes(false), &cfg, &vitest_exec).expect("dag finishes");
        let vr_check = vr_summary
            .outcomes
            .iter()
            .find(|o| o.step == "docs-samples-check")
            .unwrap();
        assert_eq!(vr_check.verdict, StepVerdict::Skipped);
        assert!(
            !vitest_red
                .started_order
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "docs-samples-check")
        );

        // Doctest failure skips docs-samples-check.
        let doctest_red = Arc::new(FakeExecutor::new(5));
        let doctest_exec: Arc<dyn StepExecutor> = Arc::clone(&doctest_red) as Arc<dyn StepExecutor>;
        let dr_summary =
            schedule_dag(&make_nodes(true), &cfg, &doctest_exec).expect("dag finishes");
        let dr_check = dr_summary
            .outcomes
            .iter()
            .find(|o| o.step == "docs-samples-check")
            .unwrap();
        assert_eq!(dr_check.verdict, StepVerdict::Skipped);
        assert!(
            !doctest_red
                .started_order
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "docs-samples-check")
        );
    }

    struct SharedPoolExecutor {
        pool: Arc<Mutex<TokenPool>>,
        peak_cpu: Arc<std::sync::atomic::AtomicUsize>,
        peak_mem: Arc<std::sync::atomic::AtomicU64>,
    }

    impl SharedPoolExecutor {
        fn sample(&self) {
            let guard = self.pool.lock().unwrap();
            self.peak_cpu
                .fetch_max(guard.used_cpu, std::sync::atomic::Ordering::SeqCst);
            self.peak_mem
                .fetch_max(guard.used_memory_gib, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl StepExecutor for SharedPoolExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            self.sample();
            if request.node.name == "t2-suite" {
                self.pool
                    .lock()
                    .unwrap()
                    .release_compute(request.node.demand);
                let sub_nodes = build_non_rust_dag(
                    "t2",
                    24,
                    64,
                    None,
                    false,
                    &super::NonRustScope::ShuffledAll,
                );
                let sub_cfg = SchedulerConfig {
                    total_cpu: 24,
                    total_memory_gib: 64,
                    fail_fast: true,
                    only: None,
                    plan: None,
                    plan_header: PlanHeader::default(),
                };
                let sub_exec: Arc<dyn StepExecutor> = Arc::new(SharedPoolExecutor {
                    pool: Arc::clone(&self.pool),
                    peak_cpu: Arc::clone(&self.peak_cpu),
                    peak_mem: Arc::clone(&self.peak_mem),
                });
                let sub_summary = schedule_dag_with_pool(
                    &sub_nodes,
                    &sub_cfg,
                    &sub_exec,
                    Arc::clone(&self.pool),
                )?;
                self.pool
                    .lock()
                    .unwrap()
                    .reacquire_compute(request.node.demand);
                assert_eq!(sub_summary.red, []);
            } else {
                std::thread::sleep(Duration::from_millis(15));
                self.sample();
            }
            Ok(RawExecutionResult {
                raw_exit_status: 0,
                effective_status: 0,
                record_status: RecordStatus::Pass,
                elapsed_secs: 0,
                failure_class: FailureClass::None,
                log_path: None,
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted: false,
            })
        }
    }

    struct WaitForReuseExecutor {
        reused_tx: Mutex<mpsc::Sender<String>>,
        reused_rx: Mutex<mpsc::Receiver<String>>,
    }

    impl StepExecutor for WaitForReuseExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            if request.node.name == "tlc" {
                // Block `tlc` until `t2-suite` resolves as `Reuse` while
                // `tlc` still holds 100% of the pool's CPU tokens.
                let resolved = self
                    .reused_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .expect("t2-suite must resolve as Reuse without waiting for tlc");
                assert_eq!(resolved, "t2-suite");
            }
            Ok(RawExecutionResult {
                raw_exit_status: 0,
                effective_status: 0,
                record_status: RecordStatus::Pass,
                elapsed_secs: 0,
                failure_class: FailureClass::None,
                log_path: None,
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: false,
                interrupted: false,
            })
        }

        fn on_non_executed(&self, outcome: &StepOutcome) {
            if outcome.action == StepAction::Reuse {
                let _ = self.reused_tx.lock().unwrap().send(outcome.step.clone());
            }
        }
    }

    #[test]
    fn beside_formal_steps_derive_demands_from_runner_grants_and_share_pool_with_nested_dag() {
        let grants = derive_runner_grants(24, 64);
        let tlc = step_demand("tlc", Kind::Beside, 24, 64);
        assert_eq!(tlc.cpu_tokens, grants.tlc_workers.clamp(1, 24));
        assert_eq!(
            tlc.memory_gib_tokens,
            grants.tlc_heap_mb.div_ceil(1024).clamp(1, 64)
        );
        let miri = step_demand("miri", Kind::Beside, 24, 64);
        assert_eq!(miri.cpu_tokens, grants.miri_jobs.clamp(1, 24));
        let loom = step_demand("loom", Kind::Beside, 24, 64);
        assert_eq!(loom.cpu_tokens, grants.loom_jobs.clamp(1, 24));

        // Shared pool prevents outer Beside + nested non-Rust DAG from exceeding 24c/64GiB.
        let pool = Arc::new(Mutex::new(TokenPool::new(24, 64)));
        let peak_cpu = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak_mem = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let entries = vec![
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];
        let nodes = build_dag(&entries, 24, 64);
        let cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 64,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let exec: Arc<dyn StepExecutor> = Arc::new(SharedPoolExecutor {
            pool: Arc::clone(&pool),
            peak_cpu: Arc::clone(&peak_cpu),
            peak_mem: Arc::clone(&peak_mem),
        });
        let summary = schedule_dag_with_pool(&nodes, &cfg, &exec, Arc::clone(&pool))
            .expect("shared-pool DAG completes without deadlock");
        assert_eq!(summary.red, []);
        assert!(
            peak_cpu.load(std::sync::atomic::Ordering::SeqCst) <= 24,
            "peak CPU exceeded 24"
        );
        assert!(
            peak_mem.load(std::sync::atomic::Ordering::SeqCst) <= 64,
            "peak RAM exceeded 64 GiB"
        );
    }

    #[test]
    fn part_scheduled_step_preserves_part_action_in_outcome() {
        let entries = vec![ListedStep {
            name: "t2-suite".to_owned(),
            kind: Kind::Step,
            stage: Stage::T2Integration,
            just: vec!["_suite".to_owned(), "t2".to_owned()],
        }];
        let nodes = build_dag(&entries, 8, 16);
        let plan = KeyValues::parse(
            "previous=none\nhead=abc\nperf.base=-\nunowned=-\nt2-suite.action=part\nt2-suite.members=crate-a\n",
        );
        let cfg = SchedulerConfig {
            total_cpu: 8,
            total_memory_gib: 16,
            fail_fast: true,
            only: None,
            plan: Some(plan),
            plan_header: PlanHeader::default(),
        };
        let exec: Arc<dyn StepExecutor> = Arc::new(FakeExecutor::new(1));
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag runs");
        let outcome = summary
            .outcomes
            .iter()
            .find(|o| o.step == "t2-suite")
            .expect("t2-suite outcome");
        assert_eq!(outcome.action, StepAction::Part);
        assert_eq!(outcome.verdict, StepVerdict::Passed);
    }

    #[test]
    fn reused_host_step_resolves_while_beside_step_occupies_full_pool() {
        let entries = vec![
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];
        // On a 4c/8GiB pool, `tlc` takes all 4 CPU tokens.
        let nodes = build_dag(&entries, 4, 8);
        let plan = KeyValues::parse(
            "previous=prev\nhead=abc\nperf.base=-\nunowned=-\ntlc.action=run\nt2-suite.action=reuse\nt2-suite.why=green on prev\n",
        );
        let (reused_tx, reused_rx) = mpsc::channel::<String>();

        let cfg = SchedulerConfig {
            total_cpu: 4,
            total_memory_gib: 8,
            fail_fast: true,
            only: None,
            plan: Some(plan),
            plan_header: PlanHeader::default(),
        };
        let exec: Arc<dyn StepExecutor> = Arc::new(WaitForReuseExecutor {
            reused_tx: Mutex::new(reused_tx),
            reused_rx: Mutex::new(reused_rx),
        });
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag completes");
        let t2 = summary
            .outcomes
            .iter()
            .find(|o| o.step == "t2-suite")
            .unwrap();
        assert_eq!(t2.action, StepAction::Reuse);
        assert_eq!(t2.verdict, StepVerdict::Reused);
    }

    #[test]
    fn build_non_rust_dag_member_scoped_omits_shuffled_all_and_unused_runners() {
        // Zero non-Rust members: only `docs-samples-check` remains.
        let empty = super::NonRustScope::Members {
            vitest: Vec::new(),
            playwright: Vec::new(),
            pytest: Vec::new(),
        };
        assert!(!empty.has_runners());
        let empty_nodes = super::build_non_rust_dag("t2", 24, 64, None, false, &empty);
        let empty_names: Vec<&str> = empty_nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(empty_names, vec!["docs-samples-check"]);
        assert_eq!(empty_nodes[0].depends_on, Vec::<String>::new());
        assert_eq!(empty_nodes[0].skip_if_failed, Vec::<String>::new());

        // TS-only subset below NON_RUST_OVERLAP_MIN_CORES: only vitest -> playwright -> docs-samples-check,
        // without `--shuffled-all` and without pytest.
        let ts_only = super::NonRustScope::Members {
            vitest: vec!["website".to_owned()],
            playwright: vec!["website".to_owned()],
            pytest: Vec::new(),
        };
        assert!(ts_only.has_runners());
        let serial_nodes = super::build_non_rust_dag("t2", 8, 45, None, false, &ts_only);
        let serial_names: Vec<&str> = serial_nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            serial_names,
            vec!["vitest", "playwright", "docs-samples-check"]
        );
        assert_eq!(
            serial_nodes[0].just,
            vec!["test", "t2", "--vitest-only", "website"]
        );
        assert_eq!(
            serial_nodes[1].just,
            vec!["test", "t2", "--playwright-only", "website"]
        );
        assert_eq!(serial_nodes[1].depends_on, vec!["vitest"]);
        assert_eq!(serial_nodes[2].depends_on, vec!["vitest", "playwright"]);

        // Python-only subset above 20 cores: only pytest + docs-samples-check.
        let py_only = super::NonRustScope::Members {
            vitest: Vec::new(),
            playwright: Vec::new(),
            pytest: vec!["sdks/python/collie-client".to_owned()],
        };
        let py_nodes = super::build_non_rust_dag("t2", 24, 64, None, false, &py_only);
        let py_names: Vec<&str> = py_nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(py_names, vec!["pytest", "docs-samples-check"]);
        assert_eq!(
            py_nodes[0].just,
            vec!["test", "t2", "--pytest-only", "sdks/python/collie-client"]
        );
        assert_eq!(py_nodes[0].depends_on, Vec::<String>::new());
        assert_eq!(py_nodes[1].depends_on, vec!["pytest"]);
        assert_eq!(py_nodes[1].skip_if_failed, Vec::<String>::new());
    }

    #[test]
    fn docs_site_axe_schedules_concurrently_with_t2_suite_after_docs_site_build() {
        struct ConcurrentAxeAndT2Executor {
            barrier: Arc<std::sync::Barrier>,
            overlapped: std::sync::atomic::AtomicBool,
            active_pair: std::sync::atomic::AtomicUsize,
        }

        impl StepExecutor for ConcurrentAxeAndT2Executor {
            fn execute(
                &self,
                request: &StepExecutionRequest,
            ) -> Result<RawExecutionResult, FatalGateError> {
                if request.node.name == "docs-site-axe" || request.node.name == "t2-suite" {
                    let prev = self.active_pair.fetch_add(1, Ordering::SeqCst);
                    if prev >= 1 {
                        self.overlapped.store(true, Ordering::SeqCst);
                    }
                    self.barrier.wait();
                    self.active_pair.fetch_sub(1, Ordering::SeqCst);
                }
                Ok(RawExecutionResult {
                    raw_exit_status: 0,
                    effective_status: 0,
                    record_status: RecordStatus::Pass,
                    elapsed_secs: 0,
                    failure_class: FailureClass::None,
                    log_path: None,
                    junit_path: None,
                    halt_kind: HaltKind::None,
                    breaker_reason: None,
                    record_evidence: Vec::new(),
                    ran_test_step: true,
                    interrupted: false,
                })
            }
        }

        let rendered = crate::gate::steps::render(crate::gate::steps::Form::T2);
        let entries = parse_listing(&rendered).expect("parse T2 listing");
        let nodes = build_dag(&entries, 24, 64);

        let axe = nodes
            .iter()
            .find(|n| n.name == "docs-site-axe")
            .expect("docs-site-axe node");
        let t2 = nodes
            .iter()
            .find(|n| n.name == "t2-suite")
            .expect("t2-suite node");

        assert_eq!(
            axe.depends_on,
            vec!["docs-site-build".to_owned()],
            "docs-site-axe should depend only on docs-site-build"
        );
        assert!(
            axe.demand.exclusive.is_none(),
            "docs-site-axe should not hold SharedCargoTarget"
        );
        assert!(
            !t2.depends_on.iter().any(|dep| dep == "docs-site-axe"),
            "t2-suite must not wait on docs-site-axe: {:?}",
            t2.depends_on
        );
        assert!(
            axe.demand.cpu_tokens + t2.demand.cpu_tokens <= 24
                && axe.demand.memory_gib_tokens + t2.demand.memory_gib_tokens <= 64,
            "docs-site-axe ({:?}) and t2-suite ({:?}) must fit concurrently in budget",
            axe.demand,
            t2.demand
        );

        // Prove actual concurrent execution in `schedule_dag` using a rendezvous barrier.
        let subset: Vec<ListedStep> = entries
            .into_iter()
            .filter(|e| {
                matches!(
                    e.name.as_str(),
                    "docs-site-build" | "docs-site-links" | "docs-site-axe" | "t2-suite"
                )
            })
            .collect();
        let sub_nodes = build_dag(&subset, 24, 64);
        let barrier = Arc::new(std::sync::Barrier::new(2));

        let exec_impl = Arc::new(ConcurrentAxeAndT2Executor {
            barrier,
            overlapped: std::sync::atomic::AtomicBool::new(false),
            active_pair: std::sync::atomic::AtomicUsize::new(0),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 64,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&sub_nodes, &cfg, &exec).expect("dag completes");
        assert_eq!(summary.red, []);
        assert!(
            exec_impl.overlapped.load(Ordering::SeqCst),
            "docs-site-axe and t2-suite must execute concurrently"
        );
    }

    #[test]
    fn docs_site_axe_reserves_playwright_workers_preventing_three_way_overlap_with_miri() {
        let axe = step_demand("docs-site-axe", Kind::Step, 12, 46);
        let t2 = step_demand("t2-suite", Kind::Step, 12, 46);
        let miri = step_demand("miri", Kind::Beside, 12, 46);

        assert_eq!(axe.cpu_tokens, 6);
        assert_eq!(t2.cpu_tokens, 6);
        assert_eq!(miri.cpu_tokens, 3);
        assert!(
            axe.cpu_tokens + t2.cpu_tokens <= 12,
            "docs-site-axe and t2-suite still fit together on 12 cores"
        );
        assert!(
            axe.cpu_tokens + t2.cpu_tokens + miri.cpu_tokens > 12,
            "miri must wait rather than 3-way oversubscribing 12 cores beside t2-suite + docs-site-axe"
        );
    }

    fn ok_raw_result() -> RawExecutionResult {
        RawExecutionResult {
            raw_exit_status: 0,
            effective_status: 0,
            record_status: RecordStatus::Pass,
            elapsed_secs: 0,
            failure_class: FailureClass::None,
            log_path: None,
            junit_path: None,
            halt_kind: HaltKind::None,
            breaker_reason: None,
            record_evidence: Vec::new(),
            ran_test_step: false,
            interrupted: false,
        }
    }

    struct ConcurrentFormalAndT2Executor {
        active_formal: AtomicUsize,
        t2_started: AtomicBool,
        all_three_active: AtomicBool,
        gate_tx: Mutex<Vec<mpsc::Sender<()>>>,
    }

    impl StepExecutor for ConcurrentFormalAndT2Executor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            match request.node.name.as_str() {
                "miri" | "loom" => {
                    self.active_formal.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = mpsc::channel();
                    self.gate_tx.lock().unwrap().push(tx);
                    if self.t2_started.load(Ordering::SeqCst)
                        && self.active_formal.load(Ordering::SeqCst) == 2
                    {
                        self.all_three_active.store(true, Ordering::SeqCst);
                    }
                    let _ = rx.recv_timeout(Duration::from_millis(500));
                    self.active_formal.fetch_sub(1, Ordering::SeqCst);
                }
                "t2-suite" => {
                    self.t2_started.store(true, Ordering::SeqCst);
                    let deadline = std::time::Instant::now() + Duration::from_millis(500);
                    while std::time::Instant::now() < deadline {
                        if self.active_formal.load(Ordering::SeqCst) == 2 {
                            self.all_three_active.store(true, Ordering::SeqCst);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    for tx in self.gate_tx.lock().unwrap().drain(..) {
                        let _ = tx.send(());
                    }
                }
                _ => {}
            }
            Ok(ok_raw_result())
        }
    }

    struct PriorityCheckExecutor {
        started: Mutex<Vec<String>>,
        release_beside: Mutex<Vec<mpsc::Sender<()>>>,
        t2_admitted_while_beside_held: AtomicBool,
    }

    impl StepExecutor for PriorityCheckExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            self.started.lock().unwrap().push(request.node.name.clone());
            if request.node.name == "t2-suite" {
                self.t2_admitted_while_beside_held
                    .store(true, Ordering::SeqCst);
                for tx in self.release_beside.lock().unwrap().drain(..) {
                    let _ = tx.send(());
                }
            } else {
                let (tx, rx) = mpsc::channel();
                self.release_beside.lock().unwrap().push(tx);
                if !self.t2_admitted_while_beside_held.load(Ordering::SeqCst) {
                    let _ = rx.recv_timeout(Duration::from_millis(500));
                }
            }
            Ok(ok_raw_result())
        }
    }

    #[test]
    fn miri_and_loom_do_not_starve_t2_suite_on_24_core_budget() {
        let entries = vec![
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "loom".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["loom".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];
        let nodes = build_dag(&entries, 24, 45);
        let miri = nodes.iter().find(|n| n.name == "miri").expect("miri node");
        let loom = nodes.iter().find(|n| n.name == "loom").expect("loom node");
        let t2 = nodes
            .iter()
            .find(|n| n.name == "t2-suite")
            .expect("t2-suite node");
        assert_eq!(miri.demand.cpu_tokens, 6);
        assert_eq!(loom.demand.cpu_tokens, 6);
        assert_eq!(t2.demand.cpu_tokens, 12);
        assert!(
            miri.demand.cpu_tokens + loom.demand.cpu_tokens + t2.demand.cpu_tokens <= 24,
            "miri + loom + t2-suite must fit concurrently on a 24-core budget"
        );

        let exec_impl = Arc::new(ConcurrentFormalAndT2Executor {
            active_formal: AtomicUsize::new(0),
            t2_started: AtomicBool::new(false),
            all_three_active: AtomicBool::new(false),
            gate_tx: Mutex::new(Vec::new()),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 45,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag completes");
        assert_eq!(summary.red, []);
        assert!(
            exec_impl.all_three_active.load(Ordering::SeqCst),
            "miri, loom, and t2-suite must execute concurrently without token starvation"
        );
    }

    #[test]
    fn critical_path_t2_suite_is_admitted_ahead_of_beside_formal_steps() {
        // tlc (12) + miri (6) + loom (6) = 24 CPU; without priority, beside steps
        // listed ahead of t2-suite in Step::ALL would consume all 24 cores and
        // starve t2-suite until one completes.
        let entries = vec![
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "loom".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["loom".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];
        let nodes = build_dag(&entries, 24, 45);
        let exec_impl = Arc::new(PriorityCheckExecutor {
            started: Mutex::new(Vec::new()),
            release_beside: Mutex::new(Vec::new()),
            t2_admitted_while_beside_held: AtomicBool::new(false),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 45,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag completes");
        assert_eq!(summary.red, []);
        let started = exec_impl.started.lock().unwrap();
        let t2_pos = started
            .iter()
            .position(|name| name == "t2-suite")
            .expect("t2-suite started");
        let loom_pos = started
            .iter()
            .position(|name| name == "loom")
            .expect("loom started");
        assert!(
            t2_pos < loom_pos,
            "t2-suite must be admitted before loom does; started order: {started:?}"
        );
    }

    #[test]
    fn expand_plan_members_replaces_synthetic_unowned_placeholder() {
        assert_eq!(
            super::expand_plan_members(":unowned xtask goodfetch-engine", "-"),
            vec!["xtask".to_owned(), "goodfetch-engine".to_owned()]
        );
        assert_eq!(
            super::expand_plan_members(":unowned xtask", "conformance/mcp/tests/a.test.ts"),
            vec![
                "conformance/mcp/tests/a.test.ts".to_owned(),
                "xtask".to_owned()
            ]
        );
    }

    struct ReservationCheckExecutor {
        active_beside_cpu: AtomicUsize,
        peak_beside_cpu_before_t2: AtomicUsize,
        active_beside_mem: AtomicUsize,
        peak_beside_mem_before_t2: AtomicUsize,
        t2_started: AtomicBool,
        beside_admitted_before_t2: AtomicUsize,
        t2_started_while_beside_held: AtomicBool,
        release_beside: Mutex<Vec<mpsc::Sender<()>>>,
        pred_release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        beside_entered_tx: Mutex<Option<mpsc::Sender<()>>>,
    }

    impl StepExecutor for ReservationCheckExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            match request.node.name.as_str() {
                "docs-samples-changed" => {
                    if let Some(rx) = self.pred_release_rx.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_millis(500));
                    }
                    // Give the scheduler one turn to admit any eligible Beside nodes
                    // before releasing the predecessor.
                    std::thread::sleep(Duration::from_millis(30));
                }
                "t2-suite" => {
                    self.t2_started.store(true, Ordering::SeqCst);
                    if self.active_beside_cpu.load(Ordering::SeqCst) > 0 {
                        self.t2_started_while_beside_held
                            .store(true, Ordering::SeqCst);
                    }
                    for tx in self.release_beside.lock().unwrap().drain(..) {
                        let _ = tx.send(());
                    }
                }
                _ => {
                    let cpu = self
                        .active_beside_cpu
                        .fetch_add(request.node.demand.cpu_tokens, Ordering::SeqCst)
                        + request.node.demand.cpu_tokens;
                    let mem = self.active_beside_mem.fetch_add(
                        usize::try_from(request.node.demand.memory_gib_tokens).unwrap(),
                        Ordering::SeqCst,
                    ) + usize::try_from(request.node.demand.memory_gib_tokens).unwrap();
                    if !self.t2_started.load(Ordering::SeqCst) {
                        self.peak_beside_cpu_before_t2
                            .fetch_max(cpu, Ordering::SeqCst);
                        self.peak_beside_mem_before_t2
                            .fetch_max(mem, Ordering::SeqCst);
                        self.beside_admitted_before_t2
                            .fetch_add(1, Ordering::SeqCst);
                        if let Some(tx) = self.beside_entered_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    }
                    // Hold Beside open until `t2-suite` starts: if Beside drained
                    // past `t2-suite`'s reservation, `t2-suite` would starve until
                    // this timeout fired.
                    let (tx, rx) = mpsc::channel();
                    self.release_beside.lock().unwrap().push(tx);
                    if !self.t2_started.load(Ordering::SeqCst) {
                        let _ = rx.recv_timeout(Duration::from_secs(2));
                    }
                    self.active_beside_cpu
                        .fetch_sub(request.node.demand.cpu_tokens, Ordering::SeqCst);
                    self.active_beside_mem.fetch_sub(
                        usize::try_from(request.node.demand.memory_gib_tokens).unwrap(),
                        Ordering::SeqCst,
                    );
                }
            }
            Ok(ok_raw_result())
        }
    }

    #[test]
    fn beside_admissions_reserve_capacity_for_pending_heavy_t2_suite() {
        let entries = vec![
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "loom".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["loom".to_owned()],
            },
            ListedStep {
                name: "docs-samples-changed".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["docs-samples-changed".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];
        // On 16 CPU / 32 GiB: docs-samples-changed=(4,8), t2-suite=(8,16),
        // tlc=(8,4), miri=(4,8), loom=(4,8).
        // While docs-samples-changed runs, t2-suite reserves 8 CPU / 16 GiB total
        // (4 extra CPU / 8 extra GiB beyond docs-samples-changed), so Beside steps
        // may occupy at most 8 CPU / 16 GiB, guaranteeing t2-suite admits
        // immediately when docs-samples-changed finishes.
        let nodes = build_dag(&entries, 16, 32);
        let (tx, rx) = mpsc::channel();
        let exec_impl = Arc::new(ReservationCheckExecutor {
            active_beside_cpu: AtomicUsize::new(0),
            peak_beside_cpu_before_t2: AtomicUsize::new(0),
            active_beside_mem: AtomicUsize::new(0),
            peak_beside_mem_before_t2: AtomicUsize::new(0),
            t2_started: AtomicBool::new(false),
            beside_admitted_before_t2: AtomicUsize::new(0),
            t2_started_while_beside_held: AtomicBool::new(false),
            release_beside: Mutex::new(Vec::new()),
            pred_release_rx: Mutex::new(Some(rx)),
            beside_entered_tx: Mutex::new(Some(tx)),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 16,
            total_memory_gib: 32,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag completes");
        assert_eq!(summary.red, []);
        assert!(
            exec_impl.beside_admitted_before_t2.load(Ordering::SeqCst) >= 1,
            "at least one Beside step must run in the unreserved half while docs-samples-changed runs"
        );
        assert!(
            exec_impl.peak_beside_cpu_before_t2.load(Ordering::SeqCst) <= 8,
            "Beside admissions must not exceed 8 unreserved CPU while t2-suite (8 CPU) is pending; observed {}",
            exec_impl.peak_beside_cpu_before_t2.load(Ordering::SeqCst)
        );
        assert!(
            exec_impl.peak_beside_mem_before_t2.load(Ordering::SeqCst) <= 16,
            "Beside admissions must not exceed 16 GiB unreserved RAM while t2-suite (16 GiB) is pending; observed {}",
            exec_impl.peak_beside_mem_before_t2.load(Ordering::SeqCst)
        );
        assert!(
            exec_impl
                .t2_started_while_beside_held
                .load(Ordering::SeqCst),
            "t2-suite must admit immediately into its reserved headroom while Beside steps are still running"
        );
    }

    #[test]
    fn heavy_step_reservation_is_deadlock_free_on_four_core_host() {
        // 1. Standard 4-core / 8 GiB T2 subset completes cleanly without starving t2-suite.
        let entries = vec![
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "loom".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["loom".to_owned()],
            },
            ListedStep {
                name: "docs-samples-changed".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["docs-samples-changed".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];
        let nodes = build_dag(&entries, 4, 8);
        let exec_impl = Arc::new(FakeExecutor::new(5));
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 4,
            total_memory_gib: 8,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("4-core dag must not deadlock");
        assert_eq!(summary.red, []);
        assert_eq!(summary.outcomes.len(), 5);

        // 2. Idle-pool escape hatch: even if a pending heavy step depends on a
        // Beside node whose demand exceeds the unreserved half on a 4-core host,
        // the scheduler admits the Beside node rather than deadlocking.
        let custom_nodes = vec![
            DagNode {
                name: "wide-beside".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
                depends_on: Vec::new(),
                skip_if_failed: Vec::new(),
                pre_skipped_reason: None,
                env_overrides: Vec::new(),
                junit_path: None,
                demand: ResourceDemand {
                    cpu_tokens: 3,
                    memory_gib_tokens: 6,
                    exclusive: None,
                },
            },
            DagNode {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
                depends_on: vec!["wide-beside".to_owned()],
                skip_if_failed: Vec::new(),
                pre_skipped_reason: None,
                env_overrides: Vec::new(),
                junit_path: None,
                demand: ResourceDemand {
                    cpu_tokens: 2,
                    memory_gib_tokens: 4,
                    exclusive: Some(ExclusiveToken::SharedCargoTarget),
                },
            },
        ];
        let exec_custom = Arc::new(FakeExecutor::new(5));
        let exec2: Arc<dyn StepExecutor> = Arc::clone(&exec_custom) as Arc<dyn StepExecutor>;
        let summary2 = schedule_dag(&custom_nodes, &cfg, &exec2)
            .expect("custom 4-core dag with wide Beside must not deadlock");
        assert_eq!(summary2.red, []);
        assert_eq!(summary2.outcomes.len(), 2);
    }

    struct ThreeBesideBarrierExecutor {
        barrier: Arc<std::sync::Barrier>,
        all_three_concurrent: AtomicBool,
        active: AtomicUsize,
    }

    impl StepExecutor for ThreeBesideBarrierExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            if matches!(request.node.name.as_str(), "tlc" | "miri" | "loom") {
                let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                if now == 3 {
                    self.all_three_concurrent.store(true, Ordering::SeqCst);
                }
                self.barrier.wait();
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(ok_raw_result())
        }
    }

    #[test]
    fn heavy_step_reservation_releases_when_t2_suite_is_reused_or_skipped() {
        let entries = vec![
            ListedStep {
                name: "tlc".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["_tlc".to_owned()],
            },
            ListedStep {
                name: "miri".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["miri".to_owned()],
            },
            ListedStep {
                name: "loom".to_owned(),
                kind: Kind::Beside,
                stage: Stage::T2Integration,
                just: vec!["loom".to_owned()],
            },
            ListedStep {
                name: "docs-samples-changed".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["docs-samples-changed".to_owned()],
            },
            ListedStep {
                name: "t2-suite".to_owned(),
                kind: Kind::Step,
                stage: Stage::T2Integration,
                just: vec!["_suite".to_owned(), "t2".to_owned()],
            },
        ];

        // Case A: t2-suite planned as `reuse` (and docs-samples-changed as `reuse`) ->
        // tlc (8) + miri (4) + loom (4) = 16 CPU all run concurrently on 16 cores.
        let nodes_reuse = build_dag(&entries, 16, 32);
        let plan = KeyValues::parse(
            "tlc.action=run\n\
             miri.action=run\n\
             loom.action=run\n\
             docs-samples-changed.action=reuse\n\
             docs-samples-changed.why=earlier\n\
             t2-suite.action=reuse\n\
             t2-suite.why=earlier\n",
        );
        let exec_reuse = Arc::new(ThreeBesideBarrierExecutor {
            barrier: Arc::new(std::sync::Barrier::new(3)),
            all_three_concurrent: AtomicBool::new(false),
            active: AtomicUsize::new(0),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_reuse) as Arc<dyn StepExecutor>;
        let cfg_reuse = SchedulerConfig {
            total_cpu: 16,
            total_memory_gib: 32,
            fail_fast: true,
            only: None,
            plan: Some(plan),
            plan_header: PlanHeader::default(),
        };
        let summary_reuse = schedule_dag(&nodes_reuse, &cfg_reuse, &exec).expect("reuse dag runs");
        assert_eq!(summary_reuse.red, []);
        assert!(
            exec_reuse.all_three_concurrent.load(Ordering::SeqCst),
            "all three Beside steps must use full 16-core capacity when t2-suite is planned Reuse"
        );

        // Case B: t2-suite pre-skipped -> reservation releases even while
        // docs-samples-changed is still pending/not-reused (or skipped too).
        let mut nodes_skip = build_dag(&entries, 16, 32);
        for node in &mut nodes_skip {
            if matches!(node.name.as_str(), "docs-samples-changed" | "t2-suite") {
                node.pre_skipped_reason = Some("pre-skipped in test".to_owned());
            }
        }
        let exec_skip = Arc::new(ThreeBesideBarrierExecutor {
            barrier: Arc::new(std::sync::Barrier::new(3)),
            all_three_concurrent: AtomicBool::new(false),
            active: AtomicUsize::new(0),
        });
        let exec2: Arc<dyn StepExecutor> = Arc::clone(&exec_skip) as Arc<dyn StepExecutor>;
        let cfg_skip = SchedulerConfig {
            total_cpu: 16,
            total_memory_gib: 32,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary_skip = schedule_dag(&nodes_skip, &cfg_skip, &exec2).expect("skip dag runs");
        assert_eq!(summary_skip.red, []);
        assert!(
            exec_skip.all_three_concurrent.load(Ordering::SeqCst),
            "all three Beside steps must use full 16-core capacity when t2-suite is Skipped"
        );
    }

    const R7_CARGO_STEPS: [&str; 18] = [
        "cross-compile",
        "lint",
        "lint-documents",
        "counts-fast",
        "quick",
        "journeys-tasks",
        "codegen-tests",
        "docs-samples-changed",
        "t2-suite",
        "pre-merge",
        "stress",
        "smoke-journeys",
        "kennel",
        "msrv",
        "feature-combinations",
        "fuzz-check",
        "proofs",
        "features-tests",
    ];

    fn assert_r7_topology_for_form(form: crate::gate::steps::Form) {
        let rendered = crate::gate::steps::render(form);
        let entries = parse_listing(&rendered).expect("parse rendered form");
        let nodes = build_dag(&entries, 24, 64);

        for non_cargo in [
            "audit",
            "docs-site-build",
            "docs-site-links",
            "docs-site-axe",
        ] {
            if let Some(node) = nodes.iter().find(|n| n.name == non_cargo) {
                assert!(
                    node.demand.exclusive.is_none(),
                    "{form:?}: non-Cargo step {non_cargo} must not hold SharedCargoTarget"
                );
            }
        }
        if let Some(audit) = nodes.iter().find(|n| n.name == "audit") {
            assert_eq!(
                audit.stage,
                Stage::PreFilter,
                "{form:?}: audit stays in PreFilter"
            );
            assert!(
                audit.depends_on.is_empty(),
                "{form:?}: audit must overlap other PreFilter steps: {:?}",
                audit.depends_on
            );
        }
        let build = nodes
            .iter()
            .find(|n| n.name == "docs-site-build")
            .unwrap_or_else(|| panic!("{form:?} missing docs-site-build"));
        let links = nodes
            .iter()
            .find(|n| n.name == "docs-site-links")
            .unwrap_or_else(|| panic!("{form:?} missing docs-site-links"));
        assert_eq!(build.stage, Stage::QuickAndLint);
        assert_eq!(links.stage, Stage::QuickAndLint);
        if form == crate::gate::steps::Form::Docs {
            assert_eq!(build.depends_on, vec!["lint-documents".to_owned()]);
        } else {
            assert_eq!(
                build.depends_on,
                Vec::<String>::new(),
                "{form:?}: docs-site-build must start immediately at QuickAndLint entry"
            );
        }
        assert_eq!(links.depends_on, vec!["docs-site-build".to_owned()]);

        for consumer in [
            "docs-site-links",
            "docs-site-axe",
            "docs-samples-changed",
            "t2-suite",
            "pre-merge",
        ] {
            if let Some(node) = nodes.iter().find(|n| n.name == consumer) {
                assert!(
                    node.depends_on.iter().any(|dep| dep == "docs-site-build"),
                    "{form:?}: {consumer} must explicitly depend on docs-site-build: {:?}",
                    node.depends_on
                );
            }
        }
        for cargo_step in R7_CARGO_STEPS {
            if let Some(node) = nodes.iter().find(|n| n.name == cargo_step) {
                assert_eq!(
                    node.demand.exclusive,
                    Some(ExclusiveToken::SharedCargoTarget),
                    "{form:?}: Cargo step {cargo_step} must hold SharedCargoTarget"
                );
            }
        }
    }

    #[rstest::rstest]
    #[case::t2(crate::gate::steps::Form::T2)]
    #[case::quick(crate::gate::steps::Form::Quick)]
    #[case::all(crate::gate::steps::Form::All)]
    #[case::docs(crate::gate::steps::Form::Docs)]
    fn r7_non_cargo_steps_drop_shared_target_while_every_cargo_step_stays_serialized(
        #[case] form: crate::gate::steps::Form,
    ) {
        assert_r7_topology_for_form(form);
    }

    struct PairOverlapAndCargoGuardExecutor {
        pair: (&'static str, &'static str),
        barrier: Arc<std::sync::Barrier>,
        pair_overlapped: AtomicBool,
        pair_active: AtomicUsize,
        active_shared: AtomicUsize,
        peak_shared: AtomicUsize,
        fail_step: Option<&'static str>,
        started: Mutex<Vec<String>>,
        completed: Mutex<Vec<String>>,
    }

    impl StepExecutor for PairOverlapAndCargoGuardExecutor {
        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            let name = request.node.name.as_str();
            self.started.lock().unwrap().push(name.to_owned());
            if request.node.demand.exclusive == Some(ExclusiveToken::SharedCargoTarget) {
                let now = self.active_shared.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_shared.fetch_max(now, Ordering::SeqCst);
            }
            if name == self.pair.0 || name == self.pair.1 {
                let now = self.pair_active.fetch_add(1, Ordering::SeqCst) + 1;
                if now == 2 {
                    self.pair_overlapped.store(true, Ordering::SeqCst);
                }
                self.barrier.wait();
                self.pair_active.fetch_sub(1, Ordering::SeqCst);
            }
            if request.node.demand.exclusive == Some(ExclusiveToken::SharedCargoTarget) {
                self.active_shared.fetch_sub(1, Ordering::SeqCst);
            }
            self.completed.lock().unwrap().push(name.to_owned());
            let mut res = ok_raw_result();
            if self.fail_step == Some(name) {
                res.raw_exit_status = 1;
                res.effective_status = 1;
                res.record_status = RecordStatus::Fail;
                res.failure_class = FailureClass::StepFailed;
            }
            Ok(res)
        }
    }

    #[test]
    fn docs_site_build_overlaps_cross_compile_without_cargo_overlap_and_precedes_consumers() {
        let rendered = crate::gate::steps::render(crate::gate::steps::Form::T2);
        let entries: Vec<ListedStep> = parse_listing(&rendered)
            .expect("parse T2 listing")
            .into_iter()
            .filter(|e| {
                matches!(
                    e.name.as_str(),
                    "cross-compile"
                        | "lint"
                        | "counts-fast"
                        | "docs-site-build"
                        | "docs-site-links"
                        | "docs-samples-changed"
                        | "t2-suite"
                )
            })
            .collect();
        let nodes = build_dag(&entries, 24, 64);
        let exec_impl = Arc::new(PairOverlapAndCargoGuardExecutor {
            pair: ("cross-compile", "docs-site-build"),
            barrier: Arc::new(std::sync::Barrier::new(2)),
            pair_overlapped: AtomicBool::new(false),
            pair_active: AtomicUsize::new(0),
            active_shared: AtomicUsize::new(0),
            peak_shared: AtomicUsize::new(0),
            fail_step: None,
            started: Mutex::new(Vec::new()),
            completed: Mutex::new(Vec::new()),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 24,
            total_memory_gib: 64,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag completes");
        assert_eq!(summary.red, []);
        assert!(
            exec_impl.pair_overlapped.load(Ordering::SeqCst),
            "docs-site-build must overlap cross-compile in QuickAndLint"
        );
        assert_eq!(
            exec_impl.peak_shared.load(Ordering::SeqCst),
            1,
            "Cargo steps must never overlap on SharedCargoTarget"
        );
        let completed = exec_impl.completed.lock().unwrap();
        let build_pos = completed
            .iter()
            .position(|s| s == "docs-site-build")
            .expect("docs-site-build completed");
        for consumer in ["docs-site-links", "docs-samples-changed", "t2-suite"] {
            let pos = completed
                .iter()
                .position(|s| s == consumer)
                .unwrap_or_else(|| panic!("{consumer} completed"));
            assert!(
                build_pos < pos,
                "docs-site-build must complete before {consumer}: {completed:?}"
            );
        }
    }

    #[test]
    fn audit_overlaps_pre_filter_and_preserves_stage_fail_fast() {
        let entries = vec![
            ListedStep {
                name: "dco".to_owned(),
                kind: Kind::Step,
                stage: Stage::PreFilter,
                just: vec!["dco".to_owned()],
            },
            ListedStep {
                name: "audit".to_owned(),
                kind: Kind::Step,
                stage: Stage::PreFilter,
                just: vec!["audit".to_owned()],
            },
            ListedStep {
                name: "notices".to_owned(),
                kind: Kind::Step,
                stage: Stage::PreFilter,
                just: vec!["notices".to_owned()],
            },
            ListedStep {
                name: "cross-compile".to_owned(),
                kind: Kind::Step,
                stage: Stage::QuickAndLint,
                just: vec!["cross-compile".to_owned()],
            },
        ];
        let nodes = build_dag(&entries, 16, 32);
        let exec_impl = Arc::new(PairOverlapAndCargoGuardExecutor {
            pair: ("dco", "audit"),
            barrier: Arc::new(std::sync::Barrier::new(2)),
            pair_overlapped: AtomicBool::new(false),
            pair_active: AtomicUsize::new(0),
            active_shared: AtomicUsize::new(0),
            peak_shared: AtomicUsize::new(0),
            fail_step: Some("audit"),
            started: Mutex::new(Vec::new()),
            completed: Mutex::new(Vec::new()),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 16,
            total_memory_gib: 32,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let summary = schedule_dag(&nodes, &cfg, &exec).expect("dag completes");
        assert!(
            exec_impl.pair_overlapped.load(Ordering::SeqCst),
            "audit must overlap dco in Stage::PreFilter"
        );
        assert_eq!(summary.red, vec![("audit".to_owned(), 1)]);
        let started = exec_impl.started.lock().unwrap();
        assert!(
            !started.iter().any(|s| s == "cross-compile"),
            "red audit in PreFilter must halt before QuickAndLint: {started:?}"
        );
    }

    struct ToctouPoolReleaseExecutor {
        pool: Arc<Mutex<TokenPool>>,
        sibling_demand: ResourceDemand,
        release_on_node: &'static str,
        return_parent_exclusive_forever: bool,
        calls: AtomicUsize,
        completed: Mutex<Vec<String>>,
    }

    impl StepExecutor for ToctouPoolReleaseExecutor {
        fn extra_exclusives(&self, node: &DagNode) -> Vec<ExclusiveToken> {
            if node.name == self.release_on_node {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    self.pool
                        .lock()
                        .unwrap()
                        .release_with_extras(self.sibling_demand, &[]);
                    return vec![ExclusiveToken::SharedCargoTarget];
                }
                if self.return_parent_exclusive_forever {
                    return vec![ExclusiveToken::SharedCargoTarget];
                }
            }
            Vec::new()
        }

        fn execute(
            &self,
            request: &StepExecutionRequest,
        ) -> Result<RawExecutionResult, FatalGateError> {
            self.completed
                .lock()
                .unwrap()
                .push(request.node.name.clone());
            Ok(ok_raw_result())
        }
    }

    fn simple_node(
        name: &str,
        cpu_tokens: usize,
        memory_gib_tokens: u64,
        exclusive: Option<ExclusiveToken>,
        depends_on: Vec<&str>,
    ) -> DagNode {
        DagNode {
            name: name.to_owned(),
            kind: Kind::Step,
            stage: Stage::T2Integration,
            just: vec![name.to_owned()],
            depends_on: depends_on.into_iter().map(str::to_owned).collect(),
            skip_if_failed: Vec::new(),
            pre_skipped_reason: None,
            env_overrides: Vec::new(),
            junit_path: None,
            demand: ResourceDemand {
                cpu_tokens,
                memory_gib_tokens,
                exclusive,
            },
        }
    }

    fn shared_pool_with_parent_and_sibling() -> (Arc<Mutex<TokenPool>>, ResourceDemand) {
        let pool = Arc::new(Mutex::new(TokenPool::new(4, 16)));
        let parent_demand = ResourceDemand {
            cpu_tokens: 4,
            memory_gib_tokens: 4,
            exclusive: Some(ExclusiveToken::SharedCargoTarget),
        };
        let sibling_demand = ResourceDemand {
            cpu_tokens: 2,
            memory_gib_tokens: 2,
            exclusive: None,
        };
        {
            let mut guard = pool.lock().unwrap();
            guard.acquire_with_extras(parent_demand, &[]);
            guard.release_compute(parent_demand);
            guard.acquire_with_extras(sibling_demand, &[]);
        }
        (pool, sibling_demand)
    }

    #[test]
    fn shared_pool_sibling_release_between_admit_and_deadlock_check_retries_instead_of_deadlocking()
    {
        let (pool, sibling_demand) = shared_pool_with_parent_and_sibling();
        let nodes = vec![
            simple_node("step-a", 3, 2, None, vec![]),
            simple_node("step-b", 1, 1, None, vec![]),
        ];
        let exec_impl = Arc::new(ToctouPoolReleaseExecutor {
            pool: Arc::clone(&pool),
            sibling_demand,
            release_on_node: "step-b",
            return_parent_exclusive_forever: false,
            calls: AtomicUsize::new(0),
            completed: Mutex::new(Vec::new()),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let cfg = SchedulerConfig {
            total_cpu: 4,
            total_memory_gib: 16,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };

        let summary = schedule_dag_with_pool(&nodes, &cfg, &exec, Arc::clone(&pool))
            .expect("sibling compute release mid-admission must retry instead of deadlocking");
        assert_eq!(summary.red, []);
        let mut completed = exec_impl.completed.lock().unwrap().clone();
        completed.sort();
        assert_eq!(completed, vec!["step-a".to_owned(), "step-b".to_owned()]);
        assert!(
            exec_impl.calls.load(Ordering::SeqCst) >= 2,
            "step-b should be attempted again after retry"
        );
    }

    #[test]
    fn real_cycle_and_parent_exclusive_deadlocks_still_fail_closed() {
        // 1. Cycle deadlock with an idle pool.
        let cycle_nodes = vec![
            simple_node("cycle-a", 1, 1, None, vec!["cycle-b"]),
            simple_node("cycle-b", 1, 1, None, vec!["cycle-a"]),
        ];
        let fake: Arc<dyn StepExecutor> = Arc::new(FakeExecutor::new(0));
        let cfg = SchedulerConfig {
            total_cpu: 4,
            total_memory_gib: 16,
            fail_fast: true,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let cycle_err =
            schedule_dag(&cycle_nodes, &cfg, &fake).expect_err("cycle must fail closed");
        assert!(
            cycle_err.message.contains("deadlocked"),
            "unexpected cycle error: {}",
            cycle_err.message
        );

        // 2. Real exclusive deadlock after a sibling releases compute: pass #1
        //    sees sibling compute contention and retries once, pass #2 sees no
        //    used compute and both nodes permanently blocked on parent's
        //    SharedCargoTarget, so it must still fail closed.
        let (pool, sibling_demand) = shared_pool_with_parent_and_sibling();
        let blocked_nodes = vec![
            simple_node(
                "blocked-a",
                3,
                2,
                Some(ExclusiveToken::SharedCargoTarget),
                vec![],
            ),
            simple_node("blocked-b", 1, 1, None, vec![]),
        ];
        let exec_impl = Arc::new(ToctouPoolReleaseExecutor {
            pool: Arc::clone(&pool),
            sibling_demand,
            release_on_node: "blocked-b",
            return_parent_exclusive_forever: true,
            calls: AtomicUsize::new(0),
            completed: Mutex::new(Vec::new()),
        });
        let exec: Arc<dyn StepExecutor> = Arc::clone(&exec_impl) as Arc<dyn StepExecutor>;
        let exclusive_err = schedule_dag_with_pool(&blocked_nodes, &cfg, &exec, Arc::clone(&pool))
            .expect_err("permanent parent-exclusive deadlock must fail closed");
        assert!(
            exclusive_err.message.contains("deadlocked"),
            "unexpected exclusive deadlock error: {}",
            exclusive_err.message
        );
        assert_eq!(exec_impl.completed.lock().unwrap().len(), 0);
    }
}
