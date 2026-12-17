//! `run.records` (ADRs 0008, 0024 and 0103): a cursor over one Dataset's
//! committed Records, read through the engine's Run reader on a read-only
//! connection of its own, never the Run's writer. It acquires credits before
//! reading from the run file so a 0-credit pause buffers no Records and holds
//! no read transaction, letting the crawl commit and retention run freely.
//! Continuing reads detect unread gaps atomically inside the read transaction
//! and return `dataset_gap` before skipping past them or claiming completion;
//! a Client can request an explicit fresh read (`fresh: true` without `after`)
//! to read the currently retained Records without retrying crawl work.

use goodfetch_engine::run::run_error;
use goodfetch_engine::runs::{RunError, RunReader};
use goodfetch_engine::{CallContext, CallError, CallStream, Handler};
use goodfetch_protocol::foxhound::dataset::{
    DATASET_GAP, DatasetGapDetails, DatasetRecord, RECORD, RUN_RECORDS, RecordsRead,
    RunRecordsParams,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use crate::open::open_dataset;
use crate::records::gaps::{GapCheck, RecordsPage};
use crate::records::{PAGE, Pages};

/// The handler of `run.records`.
pub(crate) fn handler() -> Handler {
    Handler::new(&RUN_RECORDS, read_records).streaming()
}

async fn read_records(
    params: RunRecordsParams,
    context: CallContext,
) -> Result<RecordsRead, CallError> {
    context.check_authority()?;
    if params.fresh && params.after.is_some() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`fresh` cannot be combined with `after`",
        ));
    }
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = open_dataset(&context, params.run_id.clone(), &params.dataset).await?;
    let stream = context.stream();
    let snapshot = stream.is_snapshot();
    let bounded = params.through.is_some();
    let mut confirmed_dead = false;
    let after = params.after.unwrap_or_default();
    let mut read = RecordsRead {
        count: 0,
        last: after,
    };
    let gap_check = if params.fresh {
        GapCheck::FreshStart
    } else {
        GapCheck::Always
    };
    let mut pages =
        Pages::new(&params.dataset, after, params.through, params.wall).with_gap_check(gap_check);
    loop {
        let credits = acquire_credits(stream, snapshot).await;
        if credits == 0 {
            return Ok(read);
        }
        if let Err(error) = context.check_authority() {
            refund_if_stream(stream, snapshot, credits);
            return Err(error);
        }
        // Probe writer liveness before reading when following (unbounded,
        // non-snapshot) so confirmed absence drains any final committed batch,
        // while bounded/snapshot reads avoid probing unless `!committed`.
        let live = if snapshot || bounded {
            false
        } else {
            match reader.probe_live().await.map_err(failed) {
                Ok(live) => live,
                Err(error) => {
                    refund_if_stream(stream, snapshot, credits);
                    return Err(error);
                }
            }
        };
        let outcome = match pages
            .next_records_through_capped(&mut reader, credits)
            .await
            .map_err(failed)
        {
            Ok(outcome) => outcome,
            Err(error) => {
                refund_if_stream(stream, snapshot, credits);
                return Err(error);
            }
        };
        let (page, full, committed) = match outcome {
            RecordsPage::Page {
                records,
                full,
                committed,
            } => (records, full, committed),
            RecordsPage::Gap {
                after: gap_after,
                next_retained,
            } => {
                refund_if_stream(stream, snapshot, credits);
                return Err(gap_error(&params.dataset, gap_after, next_retained));
            }
        };
        if !send_page(stream, snapshot, credits, page, &mut read).await {
            return Ok(read);
        }
        if full {
            continue;
        }
        if committed || snapshot {
            return Ok(read);
        }
        if bounded {
            match check_bounded_wait(&mut reader, &pages, &context, &mut confirmed_dead).await? {
                BoundedWait::Stop => return Ok(read),
                BoundedWait::DrainNow => continue,
                BoundedWait::Wait => {}
            }
        } else if !live {
            return Ok(read);
        }
        reader.changed().await;
    }
}

enum BoundedWait {
    Stop,
    DrainNow,
    Wait,
}

async fn send_page(
    stream: &CallStream,
    snapshot: bool,
    credits: usize,
    page: Vec<DatasetRecord>,
    read: &mut RecordsRead,
) -> bool {
    let mut sent_count = 0_usize;
    for record in page {
        let number = record.number;
        if !stream.notify_record(RECORD, number, &record).await {
            refund_if_stream(stream, snapshot, credits.saturating_sub(sent_count));
            return false;
        }
        sent_count += 1;
        read.count += 1;
        read.last = number;
    }
    refund_if_stream(stream, snapshot, credits.saturating_sub(sent_count));
    true
}

async fn check_bounded_wait(
    reader: &mut RunReader,
    pages: &Pages,
    context: &CallContext,
    confirmed_dead: &mut bool,
) -> Result<BoundedWait, CallError> {
    if *confirmed_dead {
        return Ok(BoundedWait::Stop);
    }
    let still_live = reader
        .probe_live()
        .await
        .map_err(|error| run_error(error, context))?;
    if still_live {
        return Ok(BoundedWait::Wait);
    }
    if !pages
        .has_unread_in_bound(reader)
        .await
        .map_err(|error| run_error(error, context))?
    {
        return Ok(BoundedWait::Stop);
    }
    // Drain one final read in case the writer committed its last batch between
    // our read above and `probe_live`.
    *confirmed_dead = true;
    Ok(BoundedWait::DrainNow)
}

async fn acquire_credits(stream: &CallStream, snapshot: bool) -> usize {
    if snapshot {
        return PAGE;
    }
    let immediate = stream.try_spend(PAGE);
    if immediate > 0 {
        return immediate;
    }
    stream.spend(PAGE).await
}

fn refund_if_stream(stream: &CallStream, snapshot: bool, credits: usize) {
    if !snapshot && credits > 0 {
        stream.refund(credits);
    }
}

fn gap_error(dataset: &str, after: u64, next_retained: Option<u64>) -> CallError {
    let message = match next_retained {
        Some(next) => format!(
            "unread Records of the Dataset `{dataset}` after number {after} are no longer retained (earliest remaining after {after} is {next}): start a fresh read (`fresh: true` without `after`) to read currently retained Records without retrying crawl work"
        ),
        None => format!(
            "unread Records of the Dataset `{dataset}` after number {after} are no longer retained: start a fresh read (`fresh: true` without `after`) to read currently retained Records without retrying crawl work"
        ),
    };
    CallError::new(
        &DATASET_GAP,
        message,
        &DatasetGapDetails {
            dataset: dataset.to_owned(),
            after,
            next_retained,
            fix: Some(
                "Call `run.records` with `fresh: true` and without `after` to read currently retained Records without retrying crawl work."
                    .to_owned(),
            ),
        },
    )
}
