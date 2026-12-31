//! Checkpoint resume, interrupted-Run resume, and schema-compatibility checks
//! for `crawl.start` (ADRs 0082, 0102, 0103, 0104, 0120; #5205).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use goodfetch_dataset::{Began, Datasets};
use goodfetch_engine::run::{ResumeSource, StartResume, resume_run_with, run_error, start_error};
use goodfetch_engine::runs::{
    CheckpointRead, FromCheckpoint, RecordedResume, ReopenRedeclared, RunError, StartError,
};
use goodfetch_engine::{CallContext, CallError, ResumePurpose};
use goodfetch_protocol::foxhound::crawl::CrawlStarted;
use goodfetch_protocol::foxhound::frontier::{Enqueued, PAYLOAD_SCHEMA_CHANGED};
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::run::{RunId, RunKind, StartInput, StartedAs};

use super::validate::StartBudget;
use super::{KeptDeclarations, StartSetup};
use crate::invariants::Invariants;
use crate::labels;
use crate::partition::StartResumeAttach;
use crate::redeclare::PendingDelivery;
use crate::runtime::CrawlRuntime;
use crate::work_items;

pub(super) struct ResumeTarget<'a> {
    pub(super) context: &'a CallContext,
    pub(super) run_id: RunId,
    pub(super) checkpoint: Option<PathBuf>,
    pub(super) recorded: Option<Box<RecordedResume>>,
    pub(super) detached: bool,
}

pub(super) struct ResumeFromStartArgs<'a> {
    pub(super) target: ResumeTarget<'a>,
    pub(super) recording: goodfetch_engine::run::PreparedRecording,
    pub(super) budget: StartBudget,
    pub(super) own_sinks: BTreeSet<String>,
    pub(super) runtime: &'a CrawlRuntime,
    pub(super) kept: KeptDeclarations,
    pub(super) hooks: Vec<CrawlHookDeclaration>,
    pub(super) seeds: Vec<Enqueued>,
    pub(super) start_resume_attach: Option<StartResumeAttach>,
}

pub(super) async fn start_from_checkpoint(
    context: &CallContext,
    checkpoint: PathBuf,
    run_id: RunId,
    setup: StartSetup,
    budget: StartBudget,
    own_sinks: BTreeSet<String>,
    runtime: CrawlRuntime,
) -> Result<CrawlStarted, CallError> {
    context
        .runs()
        .check_rotating_providers(budget.settings.resolved())
        .map_err(|error| goodfetch_engine::secrets::secret_error(&error))?;
    let recorded = context
        .runs()
        .recorded_start(&run_id, Some(&checkpoint))
        .await
        .map_err(|error| run_error(error, context))?;
    verify_strict_replay_checkpoint(
        &run_id,
        recorded.as_ref().and_then(RecordedResume::recording),
        setup.recording.strict_input(),
    )?;
    let (kept, hooks) = setup.declarations.into_kept();
    resume_from_start(ResumeFromStartArgs {
        target: ResumeTarget {
            context,
            run_id,
            checkpoint: Some(checkpoint),
            recorded: recorded.map(Box::new),
            detached: setup.detached,
        },
        recording: setup.recording,
        budget,
        own_sinks,
        runtime: &runtime,
        kept,
        hooks,
        seeds: setup.existing_seeds.unwrap_or_default(),
        start_resume_attach: setup.unpacked.start_resume_attach,
    })
    .await
}

fn verify_strict_replay_checkpoint(
    run_id: &RunId,
    stored_recording: Option<&serde_json::Value>,
    strict_input: Option<&goodfetch_engine::response_recording::StrictRecordingInput>,
) -> Result<(), CallError> {
    let Some(stored_recording) = stored_recording else {
        return Ok(());
    };
    if stored_recording
        .get("mode")
        .and_then(serde_json::Value::as_str)
        != Some("strict_replay")
    {
        return Ok(());
    }
    let expected = strict_input.map(|strict| {
        serde_json::to_value(strict).expect("invariant: strict recording input encodes")
    });
    if expected.as_ref() != Some(stored_recording) {
        return Err(CallError::new(
            &goodfetch_protocol::run::RUN_CONFLICT,
            format!(
                "The Run ID `{run_id}` names a `strict_replay` Run whose recording archive or effective restrictions changed."
            ),
            &goodfetch_protocol::run::RunConflictDetails {
                run_id: run_id.clone(),
                differences: vec![StartInput::Recording],
                reason: None,
            },
        ));
    }
    Ok(())
}

/// Resumes the Run (from its local run file or `checkpoint`), handing its
/// prepared Response recording and Run Limits to [`resume_run_with`] so Limits
/// are installed, the recording is attached with live `RunState` bound, any
/// explicit Partition start-resume attachment runs synchronously, and staged
/// redeclarations bind directly only after exclusive Run ownership is acquired
/// and before the resumed driver starts (#5205).
pub(super) async fn resume_from_start(
    args: ResumeFromStartArgs<'_>,
) -> Result<CrawlStarted, CallError> {
    let ResumeFromStartArgs {
        target:
            ResumeTarget {
                context,
                run_id,
                checkpoint,
                recorded,
                detached,
            },
        recording,
        budget:
            StartBudget {
                settings,
                limits,
                timeout,
            },
        own_sinks,
        runtime,
        kept,
        hooks,
        seeds,
        mut start_resume_attach,
    } = args;
    let has_hooks = !hooks.is_empty();
    // A crawl still ending the Run keeps nothing: the reopen is then
    // checked as no start's (ADR 0104's note of #2912). Stage directly under a
    // unique per-activation token so concurrent `crawl.start` calls and
    // `run.retry_failed` claims cannot overwrite or steal it.
    let mut pending = runtime
        .redeclared
        .keep_for_resume(
            &run_id,
            kept.into_tuple(),
            hooks,
            own_sinks,
            &runtime.crawls,
        )
        .await;
    // When resuming from a Checkpoint, skip `hooks::undeclared` only when the
    // start kept its declarations AND declared Hooks in code (ADR 0104's note
    // of #3541): a Checkpoint of a crawl with no Hooks still passes
    // `hooks::undeclared`, while a start that declares no Hooks (such as the
    // CLI) cannot silently bypass a Checkpoint's recorded Hooks. Redeclared
    // Labels were already validated in `build_start_setup`, so skip checking
    // stale persisted Labels whenever `pending.is_some()` (Spec #4754 / #4850).
    let redeclared = ReopenRedeclared {
        hooks: pending.is_some() && (checkpoint.is_none() || has_hooks),
        labels: pending.is_some(),
    };
    let from_checkpoint = checkpoint.map(|path| FromCheckpoint {
        path,
        rollback: None,
    });
    let purpose = if start_resume_attach.is_some() {
        ResumePurpose::PartitionStart
    } else {
        ResumePurpose::Standalone
    };
    let opening_guard = runtime.crawls.begin_opening(run_id.clone());
    let resume_outcome = resume_run_with(
        context,
        from_checkpoint,
        ResumeSource::Start(Box::new(StartResume {
            run_id,
            settings,
            timeout,
            redeclared,
            detached,
            recorded: recorded.map(|recorded| *recorded),
            recording,
            limits,
        })),
        Vec::new(),
        purpose,
        |_driver, run, context, settings| {
            if let Some(attach) = start_resume_attach.take() {
                attach(run.identity.id(), &context);
            }
            let bound = pending.take().and_then(PendingDelivery::bind);
            runtime.spawn_resumed_crawl(run, context, settings, bound);
        },
    )
    .await;
    let resumed = match resume_outcome {
        Ok(resumed) => {
            // `spawn_resumed_crawl` already installed the driver's own
            // token-keyed opening barrier and bound its redeclared activation
            // token synchronously before `resume_run_with` returned
            // `StartedAs::Resumed`, so finishing this caller's guard leaves
            // the driver's barrier armed until `Crawls::open` (or early exit)
            // while releasing immediately on `Ended`.
            opening_guard.finish();
            if let Some(pending) = pending {
                match resumed.started_as {
                    StartedAs::Ended => pending.move_to_kept(),
                    StartedAs::Resumed | StartedAs::New => pending.cancel(),
                }
            }
            resumed
        }
        Err(error) => {
            opening_guard.finish();
            if let Some(pending) = pending {
                pending.cancel();
            }
            return Err(error);
        }
    };
    Ok(CrawlStarted {
        started: resumed,
        seeds,
        partitions: Vec::new(),
    })
}

/// Whether a Run `run_id` exists (never when the start names none), returning
/// its original seed answers when it does, which a start under its ID goes on
/// with (ADR 0102), its seeds not admitted again, once it may go on under the
/// crawl's `invariants`: refused with `label_unknown` before any work when
/// a pending request names a Label the crawl no longer declares (ADR
/// 0102), with `payload_schema_changed` when a declared Label's Payload
/// schema changed and a pending Payload of it fails the new one (ADR 0082),
/// with `setting_not_applicable` when the Labels' fragments differ from those
/// the Run began with (ADR 0120), and with `dataset_unknown` or
/// `dataset_key_invalid` when `datasets` drop or key anew a Dataset that
/// holds Records (ADR 0103).
pub(super) async fn schema_unchanged(
    context: &CallContext,
    run_id: Option<&RunId>,
    checkpoint: Option<&Path>,
    invariants: &Invariants,
    datasets: &Datasets,
) -> Result<Option<Vec<Enqueued>>, CallError> {
    let Some(run_id) = run_id else {
        return Ok(None);
    };
    let declared = invariants.payloads().clone();
    let failed = |error: RunError| run_error(error, context);
    let mut reader = match context.runs().reader(run_id.clone()).await {
        Ok(reader) => reader,
        Err(RunError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    let inspect = move |connection: &rusqlite::Connection| {
        let began = labels::Fragments::read(connection)?;
        let pending = work_items::pending_labels(connection)?;
        let changed = declared.schema_changed(connection, |label| {
            work_items::pending_of(connection, label)
        })?;
        let seeds = goodfetch_frontier::seeds::read(connection)?;
        Ok((began, Began::read(connection)?, pending, changed, seeds))
    };
    let found = if let Some(checkpoint) = checkpoint {
        match reader
            .read_checkpoint(checkpoint.to_path_buf(), RunKind::Crawl, inspect)
            .await
        {
            Ok(Some(CheckpointRead::Matched(found))) => found,
            Ok(Some(CheckpointRead::WrongKind)) => {
                return Err(start_error(StartError::Conflict {
                    run_id: run_id.clone(),
                    differences: vec![StartInput::Kind],
                }));
            }
            Ok(None) => return Ok(None),
            Err(error) => return Err(failed(error)),
        }
    } else {
        match reader.read(inspect).await {
            Ok(found) => found,
            Err(RunError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(failed(error)),
        }
    };
    let (began, began_with, pending, changed, seeds) = found;
    invariants.payloads().resumes(&pending, run_id.as_str())?;
    invariants.fragments().unchanged(&began, run_id)?;
    datasets.resumes(&began_with, run_id.as_str())?;
    match changed {
        None => Ok(Some(seeds)),
        Some(changed) => Err(CallError::new(
            &PAYLOAD_SCHEMA_CHANGED,
            format!(
                "The Label `{}`'s Payload schema changed since the Run `{run_id}` began, and {} of its {} pending Payloads fail it, the first that of crawl request `{}`, so the Run did no work: give the new field a default in the schema, or start a new Run.",
                changed.label, changed.failing, changed.pending, changed.crawl_request_id
            ),
            &changed,
        )),
    }
}
