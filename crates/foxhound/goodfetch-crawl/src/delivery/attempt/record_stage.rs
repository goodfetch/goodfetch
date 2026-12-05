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

use goodfetch_dataset::Rejection;
use goodfetch_engine::mask::Scope;
use goodfetch_protocol::foxhound::crawl::CrawlRequestHandled;
use goodfetch_protocol::foxhound::hook::{CrawlHookEnding, CrawlHookStage};

use super::Answer;
use super::hook_call::{
    HookTarget, call_record_hook, run_settings_hooks, unexpected_ending_in_hook,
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
    let checked = pushed.records_mut();
    let (staged_records, staged_hashes) = checked.take_staged();
    let mut kept_records = Vec::with_capacity(staged_records.len());
    let mut kept_hashes = Vec::with_capacity(staged_hashes.len());
    let mut ended = None;
    let work = target.run.identity().metrics().counted_work();
    let datasets = target.lease.datasets();

    'records: for (mut record, schema_hash) in staged_records.into_iter().zip(staged_hashes) {
        if let Err(answer) = run_settings_hooks(
            target,
            &CrawlHookStage::BeforeRecordCommit,
            target.hooks.settings_on_record(label, &record.dataset),
            &target.leased.crawl_request.url,
            None,
        )
        .await
        {
            ended = Some(answer);
            break 'records;
        }
        let mut changed_by: Option<String> = None;
        let mut rejected_by: Option<(String, String)> = None;
        let mut disposed = false;
        for hook in target.hooks.on_record(label, &record.dataset) {
            let answer = match call_record_hook(target, hook, &record).await {
                Ok(answer) => answer,
                Err(answer) => {
                    ended = Some(answer);
                    break 'records;
                }
            };
            if let Some(ending) = answer.ending {
                match ending {
                    CrawlHookEnding::Drop { reason } => {
                        checked.record_drop(&record.dataset, mask_kept(target, &reason));
                        disposed = true;
                        break;
                    }
                    CrawlHookEnding::Reject { reason } => {
                        rejected_by = Some((reason, hook.name.clone()));
                        disposed = true;
                        break;
                    }
                    other => {
                        ended = Some(unexpected_ending_in_hook(hook, label, &other));
                        break 'records;
                    }
                }
            }
            if let Some(replacement) = answer.record
                && replacement != record.data
            {
                record.data = replacement;
                changed_by = Some(hook.name.clone());
            }
        }
        if let Some((reason, hook_name)) = rejected_by {
            checked.record_rejection(Rejection::from_hook(
                record.dataset,
                record.data,
                reason,
                hook_name,
            ));
            continue;
        }
        if disposed {
            continue;
        }
        if let Some(hook_name) = changed_by {
            match datasets.check_hook_record(&record.dataset, record.data, &hook_name, work) {
                Ok(valid_data) => {
                    record.data = valid_data;
                    kept_records.push(record);
                    kept_hashes.push(schema_hash);
                }
                Err(rejection) => {
                    checked.record_rejection(rejection);
                }
            }
        } else {
            kept_records.push(record);
            kept_hashes.push(schema_hash);
        }
    }

    checked.restore_staged(kept_records, kept_hashes);
    target.lease.put_back(pushed);
    ended.unwrap_or(Answer::Handled(handled))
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
