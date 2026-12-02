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

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, bail};

use super::steps::{Kind, Stage, Step};

/// Exclusive lock tokens guarding shared mutable workspaces or whole-host
/// execution barriers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ExclusiveToken {
    /// Steps that build or run against the shared Cargo target directory
    /// (`cross-compile`, `quick`, `pre-merge`, `t2-suite`, `stress`, `kennel`,
    /// etc.) so sibling steps never race on shared executables or artifacts.
    SharedCargoTarget,
    /// Whole-host exclusive execution barrier (`windows` under Wine, `Kind::After`),
    /// which starts only after every other step has completed and been recorded.
    ExclusiveHost,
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

    pub(crate) fn can_acquire(&self, demand: ResourceDemand) -> bool {
        if self
            .active_exclusives
            .contains(&ExclusiveToken::ExclusiveHost)
        {
            return false;
        }
        if demand.exclusive == Some(ExclusiveToken::ExclusiveHost) {
            return self.active_count == 0;
        }
        if let Some(token) = demand.exclusive
            && self.active_exclusives.contains(&token)
        {
            return false;
        }
        let (cpu, mem) = self.effective(demand);
        self.used_cpu.saturating_add(cpu) <= self.total_cpu
            && self.used_memory_gib.saturating_add(mem) <= self.total_memory_gib
    }

    pub(crate) fn acquire(&mut self, demand: ResourceDemand) {
        let (cpu, mem) = self.effective(demand);
        self.used_cpu = self.used_cpu.saturating_add(cpu);
        self.used_memory_gib = self.used_memory_gib.saturating_add(mem);
        if let Some(token) = demand.exclusive {
            self.active_exclusives.insert(token);
        }
        self.active_count = self.active_count.saturating_add(1);
    }

    pub(crate) fn release(&mut self, demand: ResourceDemand) {
        let (cpu, mem) = self.effective(demand);
        self.used_cpu = self.used_cpu.saturating_sub(cpu);
        self.used_memory_gib = self.used_memory_gib.saturating_sub(mem);
        if let Some(token) = demand.exclusive {
            self.active_exclusives.remove(&token);
        }
        self.active_count = self.active_count.saturating_sub(1);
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
    pub(crate) demand: ResourceDemand,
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
        Kind::Beside => ResourceDemand {
            cpu_tokens: (total_cpu / 4).clamp(1, 4),
            memory_gib_tokens: (total_memory_gib / 4).clamp(1, 8),
            exclusive: None,
        },
        Kind::Step | Kind::Command => {
            let heavy = matches!(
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
            );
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
/// - Host steps (`Kind::Step` / `Kind::Command`) serialize within each stage
///   and hold [`ExclusiveToken::SharedCargoTarget`], preventing `kennel` or
///   `stress` from racing with shared-target suites.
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

    let mut nodes = Vec::with_capacity(entries.len());
    let mut last_host_by_stage: BTreeMap<Stage, String> = BTreeMap::new();
    let mut last_after: Option<String> = None;

    for entry in entries {
        let mut depends_on = Vec::new();
        match entry.kind {
            Kind::Step | Kind::Command => {
                if let Some(prev) = last_host_by_stage.get(&entry.stage) {
                    depends_on.push(prev.clone());
                }
                last_host_by_stage.insert(entry.stage, entry.name.clone());
            }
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
            demand: step_demand(&entry.name, entry.kind, total_cpu, total_memory_gib),
        });
    }
    nodes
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
        "command" => Ok(Kind::Command),
        other => bail!("the kind of {step} is {other}, not step, beside, after or command"),
    }
}

/// Parsed plan header validated before any step starts.
#[derive(Clone, Debug, Default)]
pub(crate) struct PlanHeader {
    pub(crate) previous: String,
    pub(crate) planned_head: String,
    pub(crate) perf_base: Option<String>,
}

/// Resolved execution request handed to a [`StepExecutor`].
#[derive(Clone, Debug)]
pub(crate) struct StepExecutionRequest {
    pub(crate) node: DagNode,
    pub(crate) action: StepAction,
    pub(crate) members: Vec<String>,
    pub(crate) all_plan_members: Vec<String>,
    pub(crate) previous: String,
    pub(crate) planned_head: String,
    pub(crate) perf_base: Option<String>,
}

/// Result returned by a [`StepExecutor`] for one executed step.
#[derive(Clone, Debug)]
pub(crate) struct RawExecutionResult {
    pub(crate) raw_exit_status: i32,
    pub(crate) effective_status: i32,
    pub(crate) elapsed_secs: u64,
    pub(crate) failure_class: FailureClass,
    pub(crate) log_path: Option<PathBuf>,
    pub(crate) halted: bool,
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

/// Execution seam allowing deterministic unit tests with a fake executor and
/// production process-group execution through `dag_exec::ProcessStepExecutor`.
pub(crate) trait StepExecutor: Send + Sync {
    fn execute(&self, request: &StepExecutionRequest)
    -> Result<RawExecutionResult, FatalGateError>;

    fn record(&self, _node: &DagNode, _result: &RawExecutionResult) -> Result<(), FatalGateError> {
        Ok(())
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
    if node.kind == Kind::Command {
        return Ok((StepAction::Run, Vec::new(), None));
    }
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
                "the plan's action for {} is {other}, not run, part, reuse, covered, left or red",
                node.name
            ),
        }),
    }
}

fn resolve_part_members(
    node: &DagNode,
    plan: &KeyValues,
) -> Result<(StepAction, Vec<String>, Option<String>), FatalGateError> {
    if !matches!(
        node.name.as_str(),
        "pre-merge" | "t2-suite" | "stress" | "quick"
    ) {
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
        for member in listed.split_whitespace() {
            if member == ":unowned" {
                if unowned != "-" {
                    members.extend(unowned.split_whitespace().map(str::to_owned));
                }
            } else {
                members.push(member.to_owned());
            }
        }
    }
    Ok((StepAction::Part, members, None))
}

struct SchedulerState<'a> {
    nodes: &'a [DagNode],
    config: &'a SchedulerConfig,
    executor: &'a Arc<dyn StepExecutor>,
    all_plan_members: Vec<String>,
    name_to_idx: BTreeMap<&'a str, usize>,
    pool: TokenPool,
    states: Vec<NodeState>,
    outcomes: Vec<Option<StepOutcome>>,
    red: Vec<(String, i32)>,
    first_red_status: Option<i32>,
    halted_reason: Option<String>,
    breaker_tripped: Option<String>,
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
    ) -> Self {
        let all_plan_members = config
            .plan
            .as_ref()
            .and_then(|plan| plan.optional("members"))
            .map(|raw| raw.split_whitespace().map(str::to_owned).collect())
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
            pool: TokenPool::new(config.total_cpu, config.total_memory_gib),
            states: vec![NodeState::Pending; nodes.len()],
            outcomes: vec![None; nodes.len()],
            red: Vec::new(),
            first_red_status: None,
            halted_reason: None,
            breaker_tripped: None,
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
            self.outcomes[idx] = Some(outcome_from_execution(&self.nodes[idx], exec_res));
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

    fn wait_one_completion(&mut self) -> Result<(), FatalGateError> {
        if let Ok((idx, res)) = self.rx.recv_timeout(Duration::from_millis(25)) {
            self.running_count -= 1;
            self.pool.release(self.nodes[idx].demand);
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
        if let Some(reason) = &exec_res.breaker_reason
            && self.breaker_tripped.is_none()
        {
            self.breaker_tripped = Some(reason.clone());
            self.halted_reason = Some(format!(
                "circuit breaker tripped in stage t2-integration after {}",
                node.name
            ));
        }
        self.executor.record(node, &exec_res)?;
        if exec_res.effective_status != 0 {
            if matches!(node.kind, Kind::Step) {
                self.executor.keep_results(node);
            }
            self.red
                .push((node.name.clone(), exec_res.effective_status));
            self.first_red_status
                .get_or_insert(exec_res.effective_status);
        }
        self.outcomes[idx] = Some(outcome_from_execution(node, exec_res));
        Ok(())
    }

    fn admit_ready_in_stage(&mut self, stage: Stage) -> Result<bool, FatalGateError> {
        let mut admitted_any = false;
        for i in 0..self.nodes.len() {
            if self.states[i] != NodeState::Pending || self.nodes[i].stage != stage {
                continue;
            }
            let deps_done = self.nodes[i].depends_on.iter().all(|dep| {
                self.name_to_idx
                    .get(dep.as_str())
                    .is_none_or(|&dep_idx| self.states[dep_idx] == NodeState::Done)
            });
            if !deps_done {
                continue;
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
                admitted_any = true;
                continue;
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
                admitted_any = true;
                continue;
            }
            if !self.pool.can_acquire(self.nodes[i].demand) {
                continue;
            }
            let (action, members, why) =
                resolve_plan_for_node(&self.nodes[i], self.config.plan.as_ref())?;
            if self.handle_non_running_plan_action(i, action, why) {
                admitted_any = true;
                continue;
            }
            self.spawn_step(i, action, members);
            admitted_any = true;
        }
        Ok(admitted_any)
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
            halted,
            reason,
        };
        self.executor.on_non_executed(&outcome);
        self.outcomes[idx] = Some(outcome);
    }

    fn spawn_step(&mut self, idx: usize, action: StepAction, members: Vec<String>) {
        self.pool.acquire(self.nodes[idx].demand);
        self.states[idx] = NodeState::Running;
        self.running_count += 1;
        let request = StepExecutionRequest {
            node: self.nodes[idx].clone(),
            action,
            members,
            all_plan_members: self.all_plan_members.clone(),
            previous: self.config.plan_header.previous.clone(),
            planned_head: self.config.plan_header.planned_head.clone(),
            perf_base: self.config.plan_header.perf_base.clone(),
        };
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
}

fn outcome_from_execution(node: &DagNode, exec_res: RawExecutionResult) -> StepOutcome {
    let verdict = if exec_res.effective_status == 0 {
        StepVerdict::Passed
    } else if exec_res.halted {
        StepVerdict::Halted
    } else {
        StepVerdict::Failed
    };
    StepOutcome {
        step: node.name.clone(),
        stage: node.stage,
        action: StepAction::Run,
        raw_exit_status: Some(exec_res.raw_exit_status),
        verdict,
        elapsed_secs: exec_res.elapsed_secs,
        failure_class: exec_res.failure_class,
        log_path: exec_res.log_path,
        halted: exec_res.halted,
        reason: exec_res.breaker_reason,
    }
}

/// Schedules and executes `nodes` under the resource-token pool, preserving
/// ordered stages, predecessor edges, exclusive barriers, fail-fast, circuit
/// breaker halting, `GOODFETCH_GATE_ONLY`, and clean `SIGTERM`/`SIGINT` teardown.
pub(crate) fn schedule_dag(
    nodes: &[DagNode],
    config: &SchedulerConfig,
    executor: &Arc<dyn StepExecutor>,
) -> Result<DagSummary, FatalGateError> {
    let mut scheduler = SchedulerState::new(nodes, config, executor);
    let mut active_stage: Option<Stage> = None;

    loop {
        if let Some(sig) = executor.stop_signal() {
            return Ok(scheduler.finish_on_signal(sig));
        }

        let next_stage = nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| scheduler.states[*i] != NodeState::Done)
            .map(|(_, n)| n.stage)
            .min();

        let Some(stage) = next_stage else {
            if let Err(fatal) = scheduler.flush_deferred_beside() {
                scheduler.abort_running();
                return Err(fatal);
            }
            break;
        };

        if let Some(prev_stage) = active_stage
            && stage != prev_stage
        {
            if scheduler.running_count > 0 {
                if let Err(fatal) = scheduler.wait_one_completion() {
                    scheduler.abort_running();
                    return Err(fatal);
                }
                continue;
            }
            if let Err(fatal) = scheduler.flush_deferred_beside() {
                scheduler.abort_running();
                return Err(fatal);
            }
            if config.fail_fast && !scheduler.red.is_empty() {
                scheduler.halt_remaining_stages(prev_stage, stage);
                break;
            }
        }
        active_stage = Some(stage);

        let only_after_left = nodes
            .iter()
            .enumerate()
            .filter(|(i, n)| n.stage == stage && scheduler.states[*i] != NodeState::Done)
            .all(|(_, n)| n.kind == Kind::After);
        if only_after_left
            && scheduler.running_count == 0
            && !scheduler.deferred_beside.is_empty()
            && let Err(fatal) = scheduler.flush_deferred_beside()
        {
            scheduler.abort_running();
            return Err(fatal);
        }

        let admitted_any = match scheduler.admit_ready_in_stage(stage) {
            Ok(admitted) => admitted,
            Err(fatal) => {
                scheduler.abort_running();
                return Err(fatal);
            }
        };

        if scheduler.running_count > 0 {
            if let Err(fatal) = scheduler.wait_one_completion() {
                scheduler.abort_running();
                return Err(fatal);
            }
        } else if !admitted_any {
            scheduler.abort_running();
            return Err(FatalGateError {
                exit_code: 1,
                message: "gate step DAG deadlocked: no pending step could be admitted".to_owned(),
            });
        }
    }

    Ok(scheduler.take_summary(None))
}

#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "fake step executor uses host std::sync atomics and mutexes in unit tests"
)]
mod tests {
    use super::{
        DagNode, ExclusiveToken, FailureClass, KeyValues, ListedStep, PlanHeader,
        RawExecutionResult, ResourceDemand, SchedulerConfig, StepAction, StepExecutionRequest,
        StepExecutor, StepOutcome, StepVerdict, TokenPool, build_dag, parse_listing, schedule_dag,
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
        windows_overlap_detected: AtomicBool,
        started_order: Mutex<Vec<String>>,
        completed: Mutex<Vec<String>>,
        recorded: Mutex<Vec<String>>,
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
                windows_overlap_detected: AtomicBool::new(false),
                started_order: Mutex::new(Vec::new()),
                completed: Mutex::new(Vec::new()),
                recorded: Mutex::new(Vec::new()),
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
            if demand.exclusive == Some(ExclusiveToken::ExclusiveHost) && tot > 1 {
                self.windows_overlap_detected.store(true, Ordering::SeqCst);
            }
            self.started_order
                .lock()
                .unwrap()
                .push(request.node.name.clone());

            std::thread::sleep(Duration::from_millis(self.delay_ms));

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

            let status = self
                .fail_steps
                .get(&request.node.name)
                .copied()
                .unwrap_or(0);
            let breaker = self
                .trip_breaker_on
                .contains(&request.node.name)
                .then(|| format!("circuit breaker tripped after {}", request.node.name));
            Ok(RawExecutionResult {
                raw_exit_status: status,
                effective_status: status,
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
                halted: breaker.is_some(),
                breaker_reason: breaker,
                record_evidence: Vec::new(),
                ran_test_step: false,
                interrupted: false,
            })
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
}
