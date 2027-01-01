//! Taking the writer role of a Run no engine of this one's runs, to abort it
//! (ADRs 0003, 0031 and 0098): the Run's writer lock, then the next run
//! epoch, then the end the Run's table gives an abort (ADR 0128), written
//! under it. A held lock goes first to the
//! owner the Run index names, then is retried with backoff, since a
//! reader's test holds it for a moment, before the abort fails as busy. A
//! Run that needs a Product this engine is not is refused before anything
//! is written.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::run::{
    Lifecycle, Presence, RunAxes, RunConflictReason, RunId, RunIndexRow, RunInstance, RunReport,
};
use goodfetch_protocol::run_trace::{TRACE_KEEP, TraceGap, TraceGapReason, TraceKeep};

use super::folder::{Recorded, read_recorded, write_end};
use super::lifecycle::{self, Next, RunEvent};
use super::report::{self, EndFacts, ReportPart};
use super::writer::{retried, try_lock};
use super::{Aborter, Forwarder, RUN_FILE, RunError, TraceEndIndex, commit_run_end_trace_index};
use crate::audit::AuditLog;
use crate::clock::Clock;
use crate::entropy::Entropy;
use crate::events::Events;
use crate::run_index::RunIndex;
use crate::run_state::{self, RunState, RunStateOptions, RunStateTables};
use crate::run_trace::{self, RunTrace, TraceStopped};
use crate::tasks::{OwnerKind, TaskOwner};
use crate::trace;

/// An abort that takes the writer role of a Run, and what it needs.
pub(super) struct TakeOver {
    pub(super) run_id: RunId,
    pub(super) folder: PathBuf,
    pub(super) location: String,
    pub(super) by: Aborter,
    pub(super) product: Product,
    pub(super) run_state: RunStateOptions,
    pub(super) tables: Vec<RunStateTables>,
    pub(super) clock: Clock,
    pub(super) lock_retry_total: std::time::Duration,
    pub(super) audit: AuditLog,
    pub(super) entropy: Entropy,
    /// The Run index, as this engine opened it.
    pub(super) index: RunIndex,
    pub(super) events: Events,
    pub(super) forwarder: Arc<dyn Forwarder>,
    pub(super) owner: Arc<TaskOwner>,
    /// What the composition's areas add to the Run's report.
    pub(super) parts: Vec<Arc<dyn ReportPart>>,
    /// Where the Run trace counts its work when recording a taken-over raw abort.
    pub(super) work: CountedWork,
    /// Optional expected Run continuity token verified atomically under the
    /// Run's writer lock before mutating Run state (ADR 0081).
    pub(super) expected_instance: Option<RunInstance>,
}

/// What an abort does to the Run its state holds.
enum Decided {
    /// It ended already: its report.
    Report(Box<RunReport>),
    /// It stops, in this Lifecycle.
    Stop(Box<Recorded>, Lifecycle),
}

/// What taking the writer's lock came to.
enum Taken {
    /// This engine holds it.
    Lock(File),
    /// The owner the Run index names stopped the Run.
    Forwarded(Box<RunReport>),
    /// Another kept it through every retry.
    Busy,
}

/// Whether a held writer lock should be forwarded as `run.abort` before
/// retrying the lock locally.
#[derive(Clone, Copy)]
enum OnHeldLock {
    /// Forward `run.abort` to the owner the Run index names (`run.abort`).
    ForwardAbort,
    /// Retry the lock locally without forwarding `run.abort` (`run.stop`,
    /// which already tried forwarding `run.stop` to any live owner).
    RetryOnly,
}

impl TakeOver {
    /// Aborts the Run: answers the report of one that ended, has its owner
    /// stop one another engine writes, or takes its writer role and stops
    /// it.
    pub(super) async fn abort(self) -> Result<RunReport, RunError> {
        self.abort_with(OnHeldLock::ForwardAbort).await
    }

    /// As [`Self::abort`], without forwarding `run.abort` when the writer
    /// lock is held: used by `run.stop` after trying to forward `run.stop`,
    /// so a safe-point stop never escalates into a hard abort on a live owner.
    pub(super) async fn abort_local(self) -> Result<RunReport, RunError> {
        self.abort_with(OnHeldLock::RetryOnly).await
    }

    async fn abort_with(mut self, on_held: OnHeldLock) -> Result<RunReport, RunError> {
        let Some(recorded) = self.recorded().await? else {
            return Err(RunError::NotFound(self.run_id));
        };
        self.check_continuity(&recorded)?;
        let recorded = match self.decide(recorded)? {
            Decided::Report(report) => return Ok(*report),
            Decided::Stop(recorded, _) => *recorded,
        };
        if !self.product.contains(recorded.needs) {
            return Err(RunError::NotInProduct {
                run_id: self.run_id,
                needs: recorded.needs,
            });
        }
        let lock = match self.take_lock(on_held).await? {
            Taken::Lock(lock) => lock,
            Taken::Forwarded(report) => return Ok(*report),
            Taken::Busy => {
                return Err(RunError::Busy {
                    run_id: self.run_id,
                    folder: self.folder,
                });
            }
        };
        // Another engine may have ended, discarded, or replaced it before this
        // one took the writer lock: re-verify continuity atomically under the
        // lock before writing anything.
        let Some(recorded) = self.recorded().await? else {
            return Err(RunError::NotFound(self.run_id));
        };
        self.check_continuity(&recorded)?;
        let (recorded, lifecycle) = match self.decide(recorded)? {
            Decided::Report(report) => return Ok(*report),
            Decided::Stop(recorded, lifecycle) => (*recorded, lifecycle),
        };
        let report = self.stop(&recorded, lifecycle).await?;
        let row = RunIndexRow {
            run_id: self.run_id.clone(),
            location: self.location.clone(),
            kind: recorded.kind,
            needs: recorded.needs,
            tags: recorded.tags,
            lifecycle: report.lifecycle,
            verdict: Some(report.verdict.clone()),
            completeness: Some(report.completeness),
            started_at: report.started_at,
            ended_at: Some(report.ended_at),
            owner: None,
            presence: Presence::Present,
            progress_message: recorded.progress_message.clone(),
            stop_reason: report.stop_reason.clone(),
            replayed: report.replayed(),
            run_instance: recorded.run_instance,
        };
        if let Err(error) = self.index.write(row).await {
            tracing::warn!(%error, "the Run index row was not written; `runs reindex` restores it");
        }
        drop(lock);
        self.events
            .publish_axes(RunAxes {
                run_id: self.run_id,
                lifecycle: report.lifecycle,
                verdict: Some(report.verdict.clone()),
                completeness: Some(report.completeness),
            })
            .await;
        Ok(report)
    }

    /// Verifies `expected_instance` against `recorded.run_instance`, returning
    /// `ContinuityMismatch` if the Run was replaced or lacks continuity proof.
    fn check_continuity(&self, recorded: &Recorded) -> Result<(), RunError> {
        let Some(expected) = &self.expected_instance else {
            return Ok(());
        };
        match &recorded.run_instance {
            Some(actual) if actual == expected => Ok(()),
            Some(_) => Err(RunError::ContinuityMismatch {
                run_id: self.run_id.clone(),
                reason: RunConflictReason::RunReplaced,
            }),
            None => Err(RunError::ContinuityMismatch {
                run_id: self.run_id.clone(),
                reason: RunConflictReason::ContinuityUnproved,
            }),
        }
    }

    /// What the Run's table makes of the abort of the Run `recorded`
    /// holds: an ended Run's report, which it leaves as it is, or the
    /// Lifecycle a `running` one stops in.
    fn decide(&self, recorded: Recorded) -> Result<Decided, RunError> {
        let state = recorded
            .report
            .as_ref()
            .map_or(Lifecycle::Running, |report| report.lifecycle);
        match lifecycle::apply(state, RunEvent::Abort) {
            Ok(Next::To(lifecycle)) => Ok(Decided::Stop(Box::new(recorded), lifecycle)),
            Ok(Next::Unchanged) => match recorded.report {
                Some(report) => Ok(Decided::Report(Box::new(report))),
                None => Err(RunError::Internal {
                    run_id: self.run_id.clone(),
                    message: "the Run's table left a running Run running on an abort".to_owned(),
                }),
            },
            Err(refused) => Err(RunError::refused(&self.run_id, &self.folder, refused)),
        }
    }

    fn unavailable(&self, error: &impl ToString) -> RunError {
        RunError::Unavailable {
            run_id: self.run_id.clone(),
            folder: self.folder.clone(),
            error: error.to_string(),
        }
    }

    async fn recorded(&self) -> Result<Option<Recorded>, RunError> {
        let file = self.folder.join(RUN_FILE);
        let vfs = self.run_state.vfs.clone();
        self.owner
            .blocking(move || read_recorded(&file, vfs.as_deref()))
            .await
            .map_err(|error| self.unavailable(&error))
    }

    /// Takes the writer's lock; when it is held and `on_held` asks to forward,
    /// asks the owner the Run index names, then retries it with backoff.
    async fn take_lock(&mut self, on_held: OnHeldLock) -> Result<Taken, RunError> {
        if let Some(lock) = self.try_lock().await? {
            return Ok(Taken::Lock(lock));
        }
        if matches!(on_held, OnHeldLock::ForwardAbort)
            && let Some(report) = self.forward().await
        {
            return Ok(Taken::Forwarded(Box::new(report)));
        }
        let (owner, folder) = (&self.owner, &self.folder);
        let retried = retried(
            &self.clock,
            &mut self.entropy,
            self.lock_retry_total,
            || try_lock(owner, folder),
        )
        .await;
        match retried {
            Ok(Some(lock)) => Ok(Taken::Lock(lock)),
            Ok(None) => Ok(Taken::Busy),
            Err(error) => Err(self.unavailable(&error)),
        }
    }

    async fn try_lock(&self) -> Result<Option<File>, RunError> {
        try_lock(&self.owner, &self.folder)
            .await
            .map_err(|error| self.unavailable(&error))
    }

    /// Asks the owner the Run index names to abort the Run: its report, or
    /// `None` when the index names none or it did not stop the Run.
    async fn forward(&self) -> Option<RunReport> {
        let row = self.index.read(self.run_id.clone()).await;
        let owner = match row {
            Ok(row) => row?.owner?,
            Err(error) => {
                tracing::warn!(%error, "the Run index cannot be read; the writer lock is retried");
                return None;
            }
        };
        self.forwarder
            .abort(&owner, &self.run_id, &self.by, &self.owner)
            .await
    }

    /// Under the writer's lock: takes the next run epoch, then writes the
    /// Run's end under it.
    async fn stop(&self, recorded: &Recorded, lifecycle: Lifecycle) -> Result<RunReport, RunError> {
        let file = self.folder.join(RUN_FILE);
        let (options, tables) = (self.run_state.clone(), self.tables.clone());
        let next = file.clone();
        let epoch = self
            .owner
            .blocking(move || run_state::next_epoch(&next, &options, &tables, 0))
            .await
            .map_err(|error| self.unavailable(&error))?;
        tracing::info!(
            target: "goodfetch::lease",
            transition = "take_epoch",
            run_id = %self.run_id,
            run_epoch = epoch,
            "took the Run's writer role to abort it"
        );
        let writer = self.owner.child_for(OwnerKind::Run);
        let state = RunState::open(file, &self.run_state, self.tables.clone(), epoch, &writer)
            .await
            .map_err(|error| self.unavailable(&error))?;
        run_state::raw_cdp_attaches::reconcile_unconfirmed(
            &state,
            &self.audit,
            &self.run_id,
            self.clock.wall(),
        )
        .await;
        let prior_replayed = self
            .index
            .read(self.run_id.clone())
            .await
            .ok()
            .flatten()
            .is_some_and(|row| row.replayed);
        let has_recording = serde_json::from_str::<
            std::collections::BTreeMap<goodfetch_protocol::run::StartInput, serde_json::Value>,
        >(&recorded.inputs)
        .is_ok_and(|inputs| inputs.contains_key(&goodfetch_protocol::run::StartInput::Recording));
        let cache_mode = (prior_replayed && !has_recording).then(|| {
            goodfetch_protocol::response_cache::CacheMode::Replay
                .as_str()
                .to_owned()
        });
        let weakened_never = recorded
            .weakened
            .iter()
            .any(|w| w.key == TRACE_KEEP.name && w.value.as_str() == Some("never"));
        let weakened_redaction_off = recorded.weakened.iter().any(|w| {
            w.key == goodfetch_protocol::security::SECURITY_REDACTION.name
                && w.value.as_bool() == Some(false)
        });
        let scan_folder = self.folder.clone();
        let (disk_trace, mask_entries) = self
            .owner
            .blocking(move || {
                let disk_trace = run_trace::scan_disk_resume_state(&scan_folder);
                let mask_entries =
                    run_trace::collect_mask_map_entries(&scan_folder, !weakened_redaction_off)
                        .unwrap_or_default();
                (disk_trace, mask_entries)
            })
            .await;
        let trace_folder = self.folder.join("trace");
        let facts = EndFacts {
            run_id: self.run_id.clone(),
            kind: recorded.kind,
            lifecycle,
            stop_reason: Some(self.by.reason()),
            started_at: recorded.started_at,
            ended_at: self.clock.point_in_time(),
            policy_version: recorded.policy_version.clone(),
            weakened: recorded.weakened.clone(),
            settings: None,
            checkpoint: None,
            limits: Vec::new(),
            error: None,
            finished: Vec::new(),
            no_trace: None,
            cache_mode,
        };
        let parts = self.parts.clone();
        let ended = state
            .write(move |connection| {
                commit_takeover_abort_end(
                    connection,
                    facts,
                    &parts,
                    &trace_folder,
                    weakened_never,
                    !weakened_redaction_off,
                    disk_trace,
                    mask_entries,
                )
            })
            .await;
        self.write_raw_call_if_marked(&writer, ended.is_ok()).await;
        drop(state);
        writer.wait().await;
        ended.map_err(|error| self.unavailable(&error))
    }

    async fn write_raw_call_if_marked(&self, writer: &TaskOwner, succeeded: bool) {
        if let Some(meta) = trace::raw_mark().and_then(|mark| mark.meta()) {
            let outcome = if succeeded {
                Ok(())
            } else {
                Err("run_state_unavailable")
            };
            if let Err(error) = RunTrace::write_raw_call_once(
                Arc::new(writer.child_for(OwnerKind::Run)),
                &self.folder,
                self.work.clone(),
                meta.operation,
                meta.arrived_at,
                outcome,
            )
            .await
            {
                tracing::warn!(
                    %error,
                    operation = meta.operation,
                    "a taken-over raw call is not in the Run trace"
                );
            }
        }
    }
}

/// Resolves the dead Run's actual `no_trace` reason (`never`, `storage_critical`,
/// or `write_failed`), assembles and writes its final report, and commits
/// `trace_meta` / `trace_segments` / `trace_gaps` in the same SQLite
/// transaction so `run.report` and `run.timeline` agree.
#[expect(
    clippy::too_many_arguments,
    reason = "takeover abort end commits report, trace index, and durable mask map in one transaction"
)]
fn commit_takeover_abort_end(
    connection: &rusqlite::Connection,
    mut facts: EndFacts,
    parts: &[Arc<dyn ReportPart>],
    trace_folder: &Path,
    weakened_never: bool,
    redaction_enabled: bool,
    disk_trace: run_trace::DiskResumeState,
    mask_entries: Vec<run_trace::TraceMaskEntry>,
) -> rusqlite::Result<RunReport> {
    let prior_meta = run_trace::index::read_meta(connection)?;
    let keep = prior_meta.as_ref().map_or_else(
        || {
            if weakened_never {
                TraceKeep::Never
            } else {
                TraceKeep::WhenNeeded
            }
        },
        |meta| meta.keep,
    );
    let no_trace = if keep == TraceKeep::Never {
        Some(TraceStopped::kept_never(trace_folder))
    } else if let Some(mark) = prior_meta
        .as_ref()
        .and_then(|meta| meta.no_trace.as_ref())
        .filter(|mark| {
            matches!(
                mark.reason.as_str(),
                "storage_critical" | "write_failed" | "never"
            )
        })
    {
        Some(TraceStopped::from_no_trace_mark(mark, trace_folder))
    } else {
        disk_trace.stopped
    };
    facts.no_trace.clone_from(&no_trace);
    let report = report::assemble(connection, &facts, parts)?;
    write_end(connection, &report)?;
    let existing_gaps = run_trace::index::read_gaps(connection)?;
    let mut gaps = Vec::new();
    if let Some(ref stopped) = no_trace
        && let Some(reason) = run_trace::stop_gap_reason(&stopped.reason)
        && !existing_gaps.iter().any(|g| g.reason == reason)
    {
        let non_stop_gap_max = existing_gaps
            .iter()
            .filter(|g| {
                !matches!(
                    g.reason,
                    TraceGapReason::CriticalStorage | TraceGapReason::WriteFailed
                )
            })
            .map(|g| g.to_seq)
            .max()
            .unwrap_or(0);
        let seg_max = run_trace::index::max_segment_last_seq(connection)?;
        let at = seg_max
            .max(disk_trace.max_seq)
            .max(non_stop_gap_max)
            .saturating_add(1);
        gaps.push(TraceGap {
            from_seq: at,
            to_seq: at,
            reason,
            dropped_entries: None,
            evicted_bytes: None,
            recorded_at: (!stopped.stopped_at.is_empty()).then(|| stopped.stopped_at.clone()),
        });
    }
    let trace_end = TraceEndIndex {
        segments: if keep == TraceKeep::Never {
            Vec::new()
        } else {
            disk_trace.segments
        },
        gaps,
        cap_mutated: false,
        keep,
        no_trace: no_trace.as_ref().map(TraceStopped::to_no_trace_mark),
        had_takeover: prior_meta.as_ref().is_some_and(|meta| meta.had_takeover),
        had_effect: prior_meta.as_ref().is_some_and(|meta| meta.had_effect),
        redaction_enabled,
        mask_entries,
    };
    let _ = commit_run_end_trace_index(connection, &report, &trace_end)?;
    Ok(report)
}
