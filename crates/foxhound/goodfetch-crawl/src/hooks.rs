//! A crawl's Hooks in code (ADR 0104): the chain of each stage, built once
//! as the Run opens, in the order the crawl declared them, each Hook scoped
//! by its Labels and, at the Record stage, by its Datasets; and the deadline
//! each call waits under, `timeout.hook`, a Label's own value before the
//! Run's. A Hook's code is never kept in the Run's state: a start that
//! resumes the Run declares them again. Its run file keeps their names,
//! stages and scopes ([`record`]), so a reopen no start declared them for,
//! which could not call them, is refused ([`undeclared`], ADR 0104's note
//! of #2912).
//!
//! The request and page stages run in the delivery's attempt, around its
//! fetch and before its handler (`hook_call`), the Record stage after its
//! handler answered (`record_stage`). A stage none of a request's Hooks is
//! scoped to sends nothing and builds nothing. A Label a navigation or
//! after-response Hook reaches never races its tiers ([`Hooks::lets_race`]).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_dataset::Datasets;
use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::run_state::RunStateTables;
use goodfetch_engine::settings::Resolved;
use goodfetch_fetch_tier::{Choosing, LabelSettings, RunTier};
use goodfetch_protocol::foxhound::crawl::{LABEL_UNKNOWN, LabelDeclaration, LabelUnknownDetails};
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails};
use goodfetch_protocol::foxhound::fetch::{FETCH_TIER, FetchTier};
use goodfetch_protocol::foxhound::hook::{
    CrawlHookDeclaration, CrawlHookStage, HOOK_DUPLICATE, HOOK_INEFFECTIVE, HOOK_UNDECLARED,
    HookDuplicateDetails, HookIneffectiveDetails, HookUndeclaredDetails,
};
use goodfetch_protocol::plugin::HookStageName;
use goodfetch_protocol::plugin::hook::{HOOKS, HookEntry};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{RunOrigin, TIMEOUT_HOOK};
use rusqlite::{Connection, params};

/// The number of stages a Hook in code runs at.
const STAGES: usize = CrawlHookStage::ALL.len();

/// The Hooks in code of one Run, by stage, any settings-named process-Plugin
/// Hooks for those stages (parsed once at Run start, ADR 0140 F5), and the
/// deadlines their calls wait under.
#[derive(Debug)]
pub(crate) struct Hooks {
    /// Each stage's Hooks in code, in the order declared, at the stage's place
    /// in [`CrawlHookStage::ALL`].
    chains: [Vec<CrawlHookDeclaration>; STAGES],
    /// Each stage's settings-named Hooks (`hooks` setting), in layer order,
    /// built once at Run start.
    settings_chains: [Vec<HookEntry>; STAGES],
    /// The Run's `timeout.hook`.
    run_deadline: Deadline,
    /// Each Label's own `timeout.hook`, where it sets one.
    label_deadlines: BTreeMap<String, Deadline>,
}

/// Validates a crawl's declared Hooks in code at `crawl.start` (ADR 0104):
/// refuses duplicate names (`hook_duplicate`), empty `labels`/`datasets` lists
/// (`hook_ineffective`), unknown Labels/Datasets (`label_unknown`,
/// `dataset_unknown`), and navigation Hooks all of whose target Labels force a
/// non-navigating tier (`http`, `discovered_api`, `browser_fetch`) with
/// `hook_ineffective`.
pub(crate) fn validate(
    declared: &[CrawlHookDeclaration],
    labels: &BTreeMap<String, LabelDeclaration>,
    datasets: &Datasets,
    label_settings: &LabelSettings,
    resolved: &Resolved,
) -> Result<(), CallError> {
    let mut seen_names: BTreeSet<&str> = BTreeSet::new();
    let declared_labels: Vec<String> = labels.keys().cloned().collect();
    let declared_datasets: Vec<String> = datasets
        .declarations()
        .iter()
        .map(|d| d.name.clone())
        .collect();
    let run_tier = match resolved.value(&FETCH_TIER).as_str() {
        None | Some("auto") => RunTier::Auto,
        Some(_) => serde_json::from_value::<FetchTier>(resolved.value(&FETCH_TIER).clone())
            .map_or(RunTier::Auto, RunTier::Forced),
    };
    for hook in declared {
        let stage = hook.stage.as_str();
        if !seen_names.insert(hook.name.as_str()) {
            return Err(CallError::new(
                &HOOK_DUPLICATE,
                format!(
                    "The crawl declares a second Hook named `{}` at stage `{stage}`.",
                    hook.name
                ),
                &HookDuplicateDetails {
                    hook: hook.name.clone(),
                    stage: stage.to_owned(),
                },
            ));
        }
        validate_hook_scopes(hook, labels, &declared_labels, &declared_datasets)?;
        validate_navigation_hook(hook, labels, label_settings, &run_tier)?;
    }
    Ok(())
}

fn hook_ineffective(hook: &CrawlHookDeclaration, message: String) -> CallError {
    CallError::new(
        &HOOK_INEFFECTIVE,
        message,
        &HookIneffectiveDetails {
            hook: hook.name.clone(),
            stage: hook.stage.as_str().to_owned(),
        },
    )
}

fn validate_hook_scopes(
    hook: &CrawlHookDeclaration,
    labels: &BTreeMap<String, LabelDeclaration>,
    declared_labels: &[String],
    declared_datasets: &[String],
) -> Result<(), CallError> {
    let stage = hook.stage.as_str();
    if let Some(scoped_labels) = &hook.labels {
        if scoped_labels.is_empty() {
            return Err(hook_ineffective(
                hook,
                format!(
                    "The Hook `{}` at stage `{stage}` has an empty `labels` list and can never run.",
                    hook.name
                ),
            ));
        }
        for label in scoped_labels {
            if !labels.contains_key(label) {
                return Err(CallError::new(
                    &LABEL_UNKNOWN,
                    format!(
                        "The Hook `{}` scopes to Label `{label}`, which this crawl does not declare.",
                        hook.name
                    ),
                    &LabelUnknownDetails {
                        label: label.clone(),
                        declared: declared_labels.to_vec(),
                    },
                ));
            }
        }
    }
    if let Some(scoped_datasets) = &hook.datasets {
        if scoped_datasets.is_empty() {
            return Err(hook_ineffective(
                hook,
                format!(
                    "The Hook `{}` at stage `{stage}` has an empty `datasets` list and can never run.",
                    hook.name
                ),
            ));
        }
        for dataset in scoped_datasets {
            if !declared_datasets.iter().any(|known| known == dataset) {
                return Err(CallError::new(
                    &DATASET_UNKNOWN,
                    format!(
                        "The Hook `{}` scopes to Dataset `{dataset}`, which this crawl does not declare.",
                        hook.name
                    ),
                    &DatasetUnknownDetails {
                        dataset: dataset.clone(),
                        declared: declared_datasets.to_vec(),
                    },
                ));
            }
        }
    }
    Ok(())
}

fn validate_navigation_hook(
    hook: &CrawlHookDeclaration,
    labels: &BTreeMap<String, LabelDeclaration>,
    label_settings: &LabelSettings,
    run_tier: &RunTier,
) -> Result<(), CallError> {
    if !matches!(
        hook.stage,
        CrawlHookStage::BeforeNavigation | CrawlHookStage::AfterNavigation
    ) {
        return Ok(());
    }
    let targets: Vec<&str> = match &hook.labels {
        Some(scoped) => scoped.iter().map(String::as_str).collect(),
        None => labels.keys().map(String::as_str).collect(),
    };
    let all_non_navigating = !targets.is_empty()
        && targets.iter().all(|label| {
            matches!(
                label_settings.choose(label, run_tier.clone()),
                Choosing::Forced(choice)
                    if matches!(
                        choice.tier,
                        FetchTier::Http | FetchTier::DiscoveredApi | FetchTier::BrowserFetch
                    )
            )
        });
    if all_non_navigating {
        return Err(hook_ineffective(
            hook,
            format!(
                "The navigation Hook `{}` at stage `{}` can never run because all of its Labels force a non-navigating fetch tier (`http`, `discovered_api`, or `browser_fetch`).",
                hook.name,
                hook.stage.as_str()
            ),
        ));
    }
    Ok(())
}

impl Hooks {
    /// The chains of `declared`, under the Run's `resolved` settings and
    /// its Labels' `hook_timeouts`. Counts one `F5.builds` (`Row::HookBuilds`)
    /// per build so B1 proves the Hook chain is built once per Run, never at a
    /// stage (ADR 0140, issue 1481).
    pub(crate) fn of<'a>(
        declared: Vec<CrawlHookDeclaration>,
        resolved: &Resolved,
        hook_timeouts: impl IntoIterator<Item = (&'a str, u64)>,
        work: &CountedWork,
    ) -> Self {
        work.count(Row::HookBuilds);
        let mut chains: [Vec<CrawlHookDeclaration>; STAGES] = Default::default();
        for hook in declared {
            // A declaration reads only the stages this engine knows.
            if let Some(place) = place(&hook.stage) {
                chains[place].push(hook);
            }
        }
        let mut settings_chains: [Vec<HookEntry>; STAGES] = Default::default();
        if let Some(entries) = resolved
            .effective(&HOOKS)
            .and_then(|effective| effective.value.as_array())
        {
            for raw in entries {
                if let Ok(entry) = HookEntry::read(raw)
                    && let Some(place) = stage_place(&entry.stage)
                {
                    settings_chains[place].push(entry);
                }
            }
        }
        Self {
            chains,
            settings_chains,
            run_deadline: Deadline::of_resolved(Some(resolved), &TIMEOUT_HOOK),
            label_deadlines: hook_timeouts
                .into_iter()
                .map(|(label, millis)| {
                    (
                        label.to_owned(),
                        Deadline::set(&TIMEOUT_HOOK, millis, RunOrigin::Settings),
                    )
                })
                .collect(),
        }
    }

    /// The Hooks of `stage`, in the order declared.
    fn chain(&self, stage: &CrawlHookStage) -> &[CrawlHookDeclaration] {
        place(stage).map_or(&[], |place| &self.chains[place])
    }

    /// The settings-named Hooks of `stage`, in layer order.
    fn settings_chain(&self, stage: &CrawlHookStage) -> &[HookEntry] {
        place(stage).map_or(&[], |place| &self.settings_chains[place])
    }

    /// Whether any Hook runs before a request is sent, so each request's
    /// Permit is taken after it (#2905).
    pub(crate) fn before_request(&self) -> bool {
        !self.chain(&CrawlHookStage::BeforeRequest).is_empty()
            || !self
                .settings_chain(&CrawlHookStage::BeforeRequest)
                .is_empty()
    }

    /// Whether any Hook runs at the Record stage.
    pub(crate) fn at_record_stage(&self) -> bool {
        !self.chain(&CrawlHookStage::BeforeRecordCommit).is_empty()
            || !self
                .settings_chain(&CrawlHookStage::BeforeRecordCommit)
                .is_empty()
    }

    /// The Hooks of `stage` a request of `label` goes through, in the
    /// order declared.
    pub(crate) fn on_request<'a>(
        &'a self,
        stage: &CrawlHookStage,
        label: &'a str,
    ) -> impl Iterator<Item = &'a CrawlHookDeclaration> {
        self.chain(stage)
            .iter()
            .filter(move |hook| in_scope(hook.labels.as_deref(), label))
    }

    /// The settings-named Hooks of `stage` a request of `label` goes through,
    /// in layer order (before the crawl's Hooks in code, ADR 0104).
    pub(crate) fn settings_on_request<'a>(
        &'a self,
        stage: &CrawlHookStage,
        label: &'a str,
    ) -> impl Iterator<Item = &'a HookEntry> {
        self.settings_chain(stage)
            .iter()
            .filter(move |hook| in_scope(hook.labels.as_deref(), label))
    }

    /// Whether any code Hook runs at `stage` for `label`.
    pub(crate) fn has_code_hook(&self, stage: &CrawlHookStage, label: &str) -> bool {
        self.on_request(stage, label).next().is_some()
    }

    /// Whether any Hook in code matches `stage`, `label`, and optional `dataset`.
    pub(crate) fn has_matching_code_hook(
        &self,
        stage: &CrawlHookStage,
        label: &str,
        dataset: Option<&str>,
    ) -> bool {
        match dataset {
            Some(dataset) => self.on_record(label, dataset).next().is_some(),
            None => self.on_request(stage, label).next().is_some(),
        }
    }

    /// Whether a request of `label` may race its tiers: no navigation
    /// Hook reaches it, as a race's first request may win with no
    /// navigation, and no after-response Hook, as that request is judged
    /// before it wins (ADR 0104: after response runs before anything
    /// judges the response).
    pub(crate) fn lets_race(&self, label: &str) -> bool {
        [
            CrawlHookStage::AfterResponse,
            CrawlHookStage::BeforeNavigation,
            CrawlHookStage::AfterNavigation,
        ]
        .iter()
        .all(|stage| {
            self.on_request(stage, label).next().is_none()
                && self.settings_on_request(stage, label).next().is_none()
        })
    }

    /// The Record stage's Hooks a Record of `dataset`, pushed for a request
    /// of `label`, goes through, in the order declared.
    pub(crate) fn on_record<'a>(
        &'a self,
        label: &'a str,
        dataset: &'a str,
    ) -> impl Iterator<Item = &'a CrawlHookDeclaration> {
        self.on_request(&CrawlHookStage::BeforeRecordCommit, label)
            .filter(move |hook| in_scope(hook.datasets.as_deref(), dataset))
    }

    /// The Record stage's settings-named Hooks a Record of `dataset`, pushed
    /// for a request of `label`, goes through, in layer order.
    pub(crate) fn settings_on_record<'a>(
        &'a self,
        label: &'a str,
        dataset: &'a str,
    ) -> impl Iterator<Item = &'a HookEntry> {
        self.settings_on_request(&CrawlHookStage::BeforeRecordCommit, label)
            .filter(move |hook| in_scope(hook.datasets.as_deref(), dataset))
    }

    /// The deadline each call of a Hook on a request of `label` waits
    /// under: its Label's `timeout.hook`, else the Run's.
    pub(crate) fn deadline(&self, label: &str) -> &Deadline {
        self.label_deadlines
            .get(label)
            .unwrap_or(&self.run_deadline)
    }
}

/// The table that keeps in a crawl's run file its Hooks in code as its
/// latest start declared them, in that order: their names, stages and
/// scopes, never their code, which the program holds.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-crawl-hooks",
    statements: &["CREATE TABLE IF NOT EXISTS declared_hooks (
            position INTEGER NOT NULL PRIMARY KEY,
            declaration TEXT NOT NULL
        ) STRICT"],
};

/// Records `declared`, a start's Hooks in code, in place of those the run
/// file holds: none clears them.
///
/// # Errors
///
/// The run file's, when the rows cannot be written.
pub(crate) fn record(
    connection: &Connection,
    declared: &[CrawlHookDeclaration],
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("DELETE FROM declared_hooks")
        .and_then(|mut cached| cached.execute([]))?;
    let mut insert = connection
        .prepare_cached("INSERT INTO declared_hooks (position, declaration) VALUES (?1, ?2)")?;
    for (position, hook) in (0_i64..).zip(declared) {
        let declaration =
            serde_json::to_string(hook).expect("invariant: a Hook's declaration encodes as JSON");
        insert.execute(params![position, declaration])?;
    }
    Ok(())
}

/// The engine's check of a reopen of the crawl `run_id` that no start
/// under its ID declared again (`run.resume`'s, `run.retry_failed`'s):
/// `hook_undeclared` when its run file `connection` records a Hook in
/// code, which such a reopen could not call (ADR 0104's note of #2912).
///
/// # Errors
///
/// The run file's, when the rows cannot be read.
pub(crate) fn undeclared(
    connection: &Connection,
    run_id: &RunId,
) -> rusqlite::Result<Result<(), CallError>> {
    let kept: Vec<String> = connection
        .prepare_cached("SELECT declaration FROM declared_hooks ORDER BY position")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if kept.is_empty() {
        return Ok(Ok(()));
    }
    // One a later engine declared at a stage this one does not know still
    // refuses the reopen, unnamed.
    let hooks: Vec<CrawlHookDeclaration> = kept
        .iter()
        .filter_map(|declaration| serde_json::from_str(declaration).ok())
        .collect();
    let names = hooks
        .iter()
        .map(|hook| format!("`{}`", hook.name))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Err(CallError::new(
        &HOOK_UNDECLARED,
        format!(
            "The Run `{run_id}` was not reopened: its crawl declared Hooks in code ({names}), which run in its program, and no start under its ID declared them again. Resume it with `crawl.start` and its Run ID (passing `checkpoint` to resume from a Checkpoint) from that program; to retry an ended Run's failures, call `crawl.start` with its Run ID first, then `run.retry_failed`."
        ),
        &HookUndeclaredDetails {
            run_id: run_id.clone(),
            hooks,
        },
    )))
}

/// The place of `stage` in [`CrawlHookStage::ALL`]; `None` for a stage
/// this engine does not know.
fn place(stage: &CrawlHookStage) -> Option<usize> {
    CrawlHookStage::ALL.iter().position(|known| known == stage)
}

/// The place of a settings-named [`HookStageName`] in [`CrawlHookStage::ALL`].
fn stage_place(stage: &HookStageName) -> Option<usize> {
    CrawlHookStage::ALL
        .iter()
        .position(|known| known.as_str() == stage.as_str())
}

/// Whether a scope of `names`, none for every one, holds `name`.
fn in_scope(names: Option<&[String]>, name: &str) -> bool {
    names.is_none_or(|names| names.iter().any(|scoped| scoped == name))
}

#[cfg(test)]
mod tests;
