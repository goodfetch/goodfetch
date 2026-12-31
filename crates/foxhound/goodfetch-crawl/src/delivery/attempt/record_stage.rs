//! The Record stage of an attempt (ADR 0104): once its handler answered,
//! each Record the attempt pushed, in order, goes to each
//! `before_record_commit` Hook in code its Label and Dataset reach, in the
//! order the crawl declared them, one call at a time, under the attempt's
//! lease ([`super::hook_call`]). A failed attempt commits none of what it
//! staged, its enqueues, Records and Key-value writes discarded together
//! (ADR 0003), and is retried as its failure says.
//!
//! A Hook reads each Record where the attempt staged it, never copied: what
//! the attempt pushed is set aside while its Hooks run and put back after,
//! so what it stages meanwhile, after its handler answered, is discarded.
//! A Run with no Hook at the Record stage sends no message here.

use goodfetch_dataset::{Rejection, StagedRecords};
use goodfetch_engine::mask::Scope;
use goodfetch_protocol::foxhound::crawl::{CrawlRequestHandled, PushedRecord};
use goodfetch_protocol::foxhound::hook::CrawlHookStage;

use super::Answer;
use super::hook_call::{
    HookTarget, StageEnding, call_record_hook, classify_stage_ending, run_settings_hooks,
};

/// The answer of an attempt whose handler answered `handled`, once each
/// Record it is about to commit went through the Record stage's Hooks:
/// `handled` when every call returned (with changed Records re-checked once
/// against their Dataset's schema, dropped Records counted by reason, and
/// rejected Records staged into the rejection table), else how the first
/// raising Hook ended the attempt (discarding everything staged).
pub(super) async fn passed(target: HookTarget<'_>, handled: CrawlRequestHandled) -> Answer {
    let label = target.leased.crawl_request.label.as_str();
    let Some(mut pushed) = target.lease.set_aside() else {
        return Answer::Handled(handled);
    };
    let (staged, staged_fields) = pushed.take_staged_with_fields();
    let checked = pushed.records_mut();
    let mut kept = StagedRecords::with_capacity(staged.len());
    let mut kept_fields = Vec::with_capacity(staged.len());
    let mut ended = None;
    let work = target.run.identity().metrics().counted_work();
    let datasets = target.lease.datasets();
    let mut fields_iter = staged_fields.into_iter();

    'records: for mut staged_record in staged {
        let record_fields = fields_iter.next().flatten();
        if let Err(answer) = run_settings_hooks(
            target,
            &CrawlHookStage::BeforeRecordCommit,
            target
                .hooks
                .settings_on_record(label, staged_record.dataset()),
            &target.leased.crawl_request.url,
            None,
        )
        .await
        {
            ended = Some(answer);
            break 'records;
        }
        match run_code_record_hooks(target, label, staged_record.record_mut()).await {
            RecordHookOutcome::Keep(changed_by) => {
                if let Some(hook_name) = changed_by {
                    match staged_record.try_map_data(|dataset, data| {
                        datasets.check_hook_record(dataset, data, &hook_name, work)
                    }) {
                        Ok(valid) => {
                            kept.push(valid);
                            kept_fields.push(record_fields);
                        }
                        Err(rejection) => checked.record_rejection(rejection),
                    }
                } else {
                    kept.push(staged_record);
                    kept_fields.push(record_fields);
                }
            }
            RecordHookOutcome::Drop(reason) => {
                checked.record_drop(staged_record.dataset(), mask_kept(target, &reason));
            }
            RecordHookOutcome::Reject { reason, hook_name } => {
                let rec = staged_record.into_record();
                checked.record_rejection(Rejection::from_hook(
                    rec.dataset,
                    rec.data,
                    reason,
                    hook_name,
                ));
            }
            RecordHookOutcome::End(answer) => {
                ended = Some(answer);
                break 'records;
            }
        }
    }

    pushed.restore_staged_with_fields(kept, kept_fields);
    target.lease.put_back(pushed);
    ended.unwrap_or(Answer::Handled(handled))
}

enum RecordHookOutcome {
    Keep(Option<String>),
    Drop(String),
    Reject { reason: String, hook_name: String },
    End(Answer),
}

async fn run_code_record_hooks(
    target: HookTarget<'_>,
    label: &str,
    record: &mut PushedRecord,
) -> RecordHookOutcome {
    let mut changed_by: Option<String> = None;
    for hook in target.hooks.on_record(label, &record.dataset) {
        let answer = match call_record_hook(target, hook, record).await {
            Ok(answer) => answer,
            Err(answer) => return RecordHookOutcome::End(answer),
        };
        if let Some(ending) = answer.ending {
            return match classify_stage_ending(hook, label, ending) {
                Ok(StageEnding::Drop { reason }) => RecordHookOutcome::Drop(reason),
                Ok(StageEnding::Reject { reason }) => RecordHookOutcome::Reject {
                    reason,
                    hook_name: hook.name.clone(),
                },
                Ok(_) => unreachable!("before_record_commit only permits Drop or Reject"),
                Err(failure) => RecordHookOutcome::End(Answer::failed(*failure)),
            };
        }
        if let Some(replacement) = answer.record
            && replacement != record.data
        {
            record.data = replacement;
            changed_by = Some(hook.name.clone());
        }
    }
    RecordHookOutcome::Keep(changed_by)
}

fn mask_kept(target: HookTarget<'_>, text: &str) -> String {
    target
        .run
        .keys()
        .secrets()
        .mask()
        .masks()
        .apply(text, Scope::Kept)
        .into_owned()
}
