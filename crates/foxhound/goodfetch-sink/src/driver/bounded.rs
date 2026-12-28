//! Dead-letter retry, backfill, single-delivery redelivery and async
//! `timeout.sink_write`-bounded delivery on [`Driver`] (ADRs 0026, 0059
//! and 0080).

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Arc;

use futures_util::stream::{FuturesOrdered, StreamExt as _};
use goodfetch_dataset::Query;
use goodfetch_engine::mask::Scope;
use rusqlite::Connection;
use serde_json::Value;

use crate::contract::{
    Batch, Delivered, DeliveryId, Failure, FailureKind, Primitives, RunCopy, Written,
};
use crate::dead_letters::{self, DeadLetter};
use crate::throughput::write_bounded;

use super::{Driver, RedeliverOutcome, RetryOutcome, Status, key_of, parse_delivery_target};

/// A dead letter whose key and declared schema were pre-read from `run.sqlite`
/// so outbound retries can run without holding a SQLite connection open.
pub(crate) struct PreparedDeadLetter {
    entry: DeadLetter,
    key: Result<Option<Value>, DeadLetter>,
    declared_schema: Option<Value>,
}

impl<S: Primitives> Driver<S> {
    /// Delivers pending Records asynchronously, bounding each write with
    /// `timeout.sink_write` on the driver's [`Clock`](goodfetch_engine::clock::Clock)
    /// (ADRs 0026, 0059 and 0080).
    ///
    /// `write` receives each batch sized to `batch.max_records` and
    /// `batch.max_bytes` and gated by the token bucket; if `write` does not
    /// finish before `self.write_timeout()`, its future is dropped, adaptive
    /// concurrency lowers, and delivery returns [`Status::Behind`] with
    /// `deadline_exceeded` so the next call retries on schedule.
    ///
    /// # Errors
    ///
    /// The run file's, when its Records cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future stops polling `write`; any batch already
    /// accepted by the destination is deduplicated on the next pass by its
    /// delivery ID and run epoch, and `self.delivered` is left unadvanced so
    /// the next pass re-probes before sending again.
    pub async fn deliver_with<F, Fut>(
        &mut self,
        run_file: &Connection,
        mut write: F,
    ) -> rusqlite::Result<Status>
    where
        F: FnMut(Batch) -> Fut,
        Fut: Future<Output = Result<Written, Failure>>,
    {
        let mut delivered = match self.begin_delivery_pass() {
            Ok(delivered) => delivered,
            Err(early) => return Ok(early),
        };
        let rejected_before = self.dead_letters.len();
        let run = self.run.clone();
        for index in 0..self.datasets.len() {
            let dataset = self.datasets[index].clone();
            let fields = match self.keying.as_mut() {
                Some(keying) => Some(keying.fields(run_file, &dataset)?),
                None => None,
            };
            let declared_schema = self.declared_schema(run_file, &dataset)?;
            if let Some(early) = self
                .deliver_dataset_bounded(
                    run_file,
                    &run,
                    &dataset,
                    fields.as_deref(),
                    declared_schema.as_ref(),
                    &mut delivered,
                    &mut write,
                )
                .await?
            {
                return Ok(early);
            }
        }
        Ok(self.complete_delivery_pass(delivered, rejected_before))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dataset delivery loop threads run identity, schema, cursor and async writer without extra allocations"
    )]
    async fn deliver_dataset_bounded<F, Fut>(
        &mut self,
        run_file: &Connection,
        run: &RunCopy,
        dataset: &str,
        fields: Option<&[String]>,
        declared_schema: Option<&Value>,
        delivered: &mut BTreeMap<String, u64>,
        write: &mut F,
    ) -> rusqlite::Result<Option<Status>>
    where
        F: FnMut(Batch) -> Fut,
        Fut: Future<Output = Result<Written, Failure>>,
    {
        let delivered_before = self.delivered_count;
        let mut read_cursor = delivered.clone();
        let mut in_flight = FuturesOrdered::new();
        let mut drained = VecDeque::new();
        let mut eof = false;
        let mut trailing_missing_dls = Vec::new();
        let mut other_in_flight_polled = false;
        loop {
            if drained.is_empty() {
                while !eof && in_flight.len() < self.concurrency.limit() {
                    if !in_flight.is_empty() && !self.has_write_token() {
                        break;
                    }
                    let read = self.read_chunk(run_file, dataset, fields, &mut read_cursor)?;
                    let Some((records, last)) = read.chunk else {
                        trailing_missing_dls.extend(read.missing_key_dead_letters);
                        eof = true;
                        break;
                    };
                    if let Some(behind) = self.acquire_write_token() {
                        self.preserve_delivered_on_quota(
                            &behind,
                            delivered_before,
                            other_in_flight_polled,
                            delivered,
                        );
                        return Ok(Some(behind));
                    }
                    read_cursor.insert(dataset.to_owned(), last);
                    let records: Arc<[Delivered]> = Arc::from(records);
                    let records_ref = Arc::clone(&records);
                    let batch = Batch {
                        run: run.clone(),
                        dataset: dataset.to_owned(),
                        declared_schema: declared_schema.cloned(),
                        records,
                    };
                    let clock = self.clock;
                    let timeout = self.write_timeout;
                    let fut = write(batch);
                    let missing_dls = read.missing_key_dead_letters;
                    in_flight.push_back(async move {
                        let result = write_bounded(clock, timeout, fut).await;
                        (records_ref, missing_dls, last, result)
                    });
                }
            }

            let next_item = if let Some(item) = drained.pop_front() {
                Some(item)
            } else {
                if in_flight.len() > 1 {
                    other_in_flight_polled = true;
                }
                in_flight.next().await
            };
            let Some((records_ref, missing_dls, last, result)) = next_item else {
                break;
            };
            self.dead_letters.extend(missing_dls);
            // Before running sequential `split_rejected_bounded` retries on a
            // rejected batch, drain any sibling in-flight futures so their
            // `write_bounded` timers cannot expire while unpolled.
            if matches!(
                result,
                Err(ref failure) if failure.kind() == FailureKind::RejectedRecords
            ) {
                while let Some(sibling) = in_flight.next().await {
                    other_in_flight_polled = true;
                    drained.push_back(sibling);
                }
            }
            if let Some(early) = self
                .handle_bounded_result(
                    run,
                    dataset,
                    declared_schema,
                    records_ref,
                    last,
                    result,
                    delivered,
                    write,
                )
                .await
            {
                self.preserve_delivered_on_quota(
                    &early,
                    delivered_before,
                    other_in_flight_polled,
                    delivered,
                );
                return Ok(Some(early));
            }
        }
        if !trailing_missing_dls.is_empty() {
            self.dead_letters.extend(trailing_missing_dls);
            if let Some(&skipped_to) = read_cursor.get(dataset) {
                delivered.insert(dataset.to_owned(), skipped_to);
            }
        }
        Ok(None)
    }

    fn preserve_delivered_on_quota(
        &mut self,
        early: &Status,
        delivered_before: u64,
        other_in_flight_polled: bool,
        delivered: &BTreeMap<String, u64>,
    ) {
        if matches!(
            early,
            Status::Behind { failure, .. } if failure.kind() == FailureKind::QuotaExhausted
        ) && self.delivered_count == delivered_before
            && !other_in_flight_polled
        {
            self.delivered = Some(delivered.clone());
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completion handler updates watermark, concurrency and split-on-reject state in one place"
    )]
    async fn handle_bounded_result<F, Fut>(
        &mut self,
        run: &RunCopy,
        dataset: &str,
        declared_schema: Option<&Value>,
        records_ref: Arc<[Delivered]>,
        last: u64,
        result: Result<Written, Failure>,
        delivered: &mut BTreeMap<String, u64>,
        write: &mut F,
    ) -> Option<Status>
    where
        F: FnMut(Batch) -> Fut,
        Fut: Future<Output = Result<Written, Failure>>,
    {
        match result {
            Ok(Written::Delivered) => {
                self.concurrency.record_success();
                self.delivered_count = self
                    .delivered_count
                    .saturating_add(u64::try_from(records_ref.len()).unwrap_or(u64::MAX));
                self.count_late_deliveries(&records_ref);
                delivered.insert(dataset.to_owned(), last);
                None
            }
            Ok(Written::Superseded { run_epoch }) => Some(Status::Superseded { run_epoch }),
            Err(failure) => {
                if failure.kind() != FailureKind::RejectedRecords {
                    return Some(self.handle_failure(failure));
                }
                if let Some(early) = self
                    .split_rejected_bounded(
                        run,
                        dataset,
                        declared_schema,
                        records_ref,
                        failure,
                        write,
                    )
                    .await
                {
                    return Some(early);
                }
                delivered.insert(dataset.to_owned(), last);
                None
            }
        }
    }

    async fn split_rejected_bounded<F, Fut>(
        &mut self,
        run: &RunCopy,
        dataset: &str,
        declared_schema: Option<&Value>,
        records: Arc<[Delivered]>,
        initial_failure: Failure,
        write: &mut F,
    ) -> Option<Status>
    where
        F: FnMut(Batch) -> Fut,
        Fut: Future<Output = Result<Written, Failure>>,
    {
        if records.len() == 1 {
            let reason = initial_failure.masked_reason(&self.masks);
            self.push_dead_letter(run, dataset, records[0].clone(), &reason);
            return None;
        }
        let mid = records.len() / 2;
        let left: Arc<[Delivered]> = Arc::from(&records[..mid]);
        let right: Arc<[Delivered]> = Arc::from(&records[mid..]);
        let mut stack = vec![right, left];
        while let Some(chunk) = stack.pop() {
            if let Some(behind) = self.acquire_write_token() {
                return Some(behind);
            }
            let count = chunk.len();
            let records_ref = Arc::clone(&chunk);
            let batch = Batch {
                run: run.clone(),
                dataset: dataset.to_owned(),
                declared_schema: declared_schema.cloned(),
                records: chunk,
            };
            match write_bounded(self.clock, self.write_timeout, write(batch)).await {
                Ok(Written::Delivered) => {
                    self.concurrency.record_success();
                    self.delivered_count = self
                        .delivered_count
                        .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
                    self.count_late_deliveries(&records_ref);
                }
                Ok(Written::Superseded { run_epoch }) => {
                    return Some(Status::Superseded { run_epoch });
                }
                Err(failure) => {
                    if failure.kind() != FailureKind::RejectedRecords {
                        return Some(self.handle_failure(failure));
                    }
                    if records_ref.len() == 1 {
                        let reason = failure.masked_reason(&self.masks);
                        self.push_dead_letter(run, dataset, records_ref[0].clone(), &reason);
                    } else {
                        let mid = records_ref.len() / 2;
                        let left: Arc<[Delivered]> = Arc::from(&records_ref[..mid]);
                        let right: Arc<[Delivered]> = Arc::from(&records_ref[mid..]);
                        stack.push(right);
                        stack.push(left);
                    }
                }
            }
        }
        None
    }

    /// Computes `entry`'s key for a retry, or returns the updated rejected
    /// [`DeadLetter`] when a keyed Sink's Record still lacks a key field.
    fn retry_key(
        &mut self,
        run_file: &Connection,
        entry: &DeadLetter,
    ) -> rusqlite::Result<Result<Option<Value>, DeadLetter>> {
        let Some(keying) = self.keying.as_mut() else {
            return Ok(Ok(None));
        };
        let fields = keying.fields(run_file, &entry.dataset)?;
        Ok(match key_of(&fields, &entry.value) {
            Ok(key) => Ok(Some(key)),
            Err(field) => {
                let reason = format!(
                    "Record {} of the Dataset `{}` has no key field `{field}`",
                    entry.number, entry.dataset
                );
                Err(DeadLetter {
                    reason: self.masks.apply(&reason, Scope::Kept).into_owned(),
                    attempts: entry.attempts.saturating_add(1),
                    ..entry.clone()
                })
            }
        })
    }

    /// Pre-reads key and schema metadata for `entries` from `run_file` so
    /// [`Self::retry_prepared_dead_letters_while`] can perform outbound retries
    /// without holding `run.sqlite` open across network I/O.
    pub(crate) fn prepare_dead_letters(
        &mut self,
        run_file: &Connection,
        entries: Vec<DeadLetter>,
    ) -> rusqlite::Result<Vec<PreparedDeadLetter>> {
        let mut prepared = Vec::with_capacity(entries.len());
        for entry in entries {
            let key = self.retry_key(run_file, &entry)?;
            let declared_schema = if key.is_ok() {
                self.declared_schema(run_file, &entry.dataset)?
            } else {
                None
            };
            prepared.push(PreparedDeadLetter {
                entry,
                key,
                declared_schema,
            });
        }
        Ok(prepared)
    }

    /// Retries pre-loaded dead letters without holding a SQLite connection open
    /// across outbound network I/O, checking `should_continue` before probing
    /// and before each entry.
    pub(crate) fn retry_prepared_dead_letters_while(
        &mut self,
        entries: &[PreparedDeadLetter],
        mut should_continue: impl FnMut() -> bool,
    ) -> RetryOutcome {
        if let Some((reason, failure)) = &self.paused {
            return RetryOutcome::empty(Status::Paused {
                reason: *reason,
                failure: failure.clone(),
            });
        }
        if entries.is_empty() || !should_continue() {
            return RetryOutcome::empty(Status::Complete);
        }
        if let Err(early) = self.ensure_probed_for_retry() {
            return RetryOutcome::empty(early);
        }
        let mut delivered = Vec::new();
        let mut still_rejected = Vec::new();
        for prepared in entries {
            if !should_continue() {
                break;
            }
            match self.retry_one_prepared_dead_letter(prepared) {
                RetryEntryOutcome::Delivered => delivered.push(prepared.entry.delivery_id.clone()),
                RetryEntryOutcome::StillRejected(rejected) => still_rejected.push(rejected),
                RetryEntryOutcome::Early(status) => {
                    return RetryOutcome {
                        delivered,
                        still_rejected,
                        status,
                    };
                }
            }
        }
        let status = if still_rejected.is_empty() {
            Status::Complete
        } else {
            Status::CompleteWithRejections
        };
        RetryOutcome {
            delivered,
            still_rejected,
            status,
        }
    }

    fn retry_one_prepared_dead_letter(
        &mut self,
        prepared: &PreparedDeadLetter,
    ) -> RetryEntryOutcome {
        let key = match &prepared.key {
            Ok(key) => key.clone(),
            Err(rejected) => return RetryEntryOutcome::StillRejected(rejected.clone()),
        };
        self.write_retried_dead_letter(&prepared.entry, key, prepared.declared_schema.clone())
    }

    fn write_retried_dead_letter(
        &mut self,
        entry: &DeadLetter,
        key: Option<Value>,
        declared_schema: Option<Value>,
    ) -> RetryEntryOutcome {
        let run = if entry.run.run_id == self.run.run_id {
            self.run.clone()
        } else {
            entry.run.clone()
        };
        let batch = Batch {
            run: run.clone(),
            dataset: entry.dataset.clone(),
            declared_schema,
            records: Arc::from([Delivered {
                delivery_id: entry.delivery_id.clone(),
                number: entry.number,
                committed_at: entry.committed_at.clone(),
                value: entry.value.clone(),
                key,
            }]),
        };
        match self.sink.write_with_timeout(&batch, self.write_timeout) {
            Ok(Written::Delivered) => {
                self.concurrency.record_success();
                self.delivered_count = self.delivered_count.saturating_add(1);
                self.count_late_deliveries(&batch.records);
                RetryEntryOutcome::Delivered
            }
            Ok(Written::Superseded { run_epoch }) => {
                RetryEntryOutcome::Early(Status::Superseded { run_epoch })
            }
            Err(error) => {
                let failure = self.sink.map_failure(error);
                if failure.kind() == FailureKind::RejectedRecords {
                    RetryEntryOutcome::StillRejected(DeadLetter {
                        run,
                        reason: failure.masked_reason(&self.masks),
                        attempts: entry.attempts.saturating_add(1),
                        ..entry.clone()
                    })
                } else {
                    self.delivered = None;
                    RetryEntryOutcome::Early(self.handle_failure(failure))
                }
            }
        }
    }

    /// Retries each dead letter in `entries` one by one against the
    /// destination (ADR 0026), reading any Dataset key from `run_file`
    /// under a keyed mode. Reports which succeeded (to remove) and which
    /// were rejected again (to keep with incremented attempt counts).
    ///
    /// # Errors
    ///
    /// The run file's, when a Dataset's declared key cannot be read.
    pub fn retry_dead_letters(
        &mut self,
        run_file: &Connection,
        entries: &[DeadLetter],
    ) -> rusqlite::Result<RetryOutcome> {
        self.retry_dead_letters_while(run_file, entries, || true)
    }

    /// Like [`Self::retry_dead_letters`], but checks `should_continue` before
    /// probing the destination and before sending each entry so an aborted
    /// caller stops outbound retries immediately.
    pub(crate) fn retry_dead_letters_while(
        &mut self,
        run_file: &Connection,
        entries: &[DeadLetter],
        mut should_continue: impl FnMut() -> bool,
    ) -> rusqlite::Result<RetryOutcome> {
        if let Some((reason, failure)) = &self.paused {
            return Ok(RetryOutcome::empty(Status::Paused {
                reason: *reason,
                failure: failure.clone(),
            }));
        }
        if entries.is_empty() || !should_continue() {
            return Ok(RetryOutcome::empty(Status::Complete));
        }
        if let Err(early) = self.ensure_probed_for_retry() {
            return Ok(RetryOutcome::empty(early));
        }
        let mut delivered = Vec::new();
        let mut still_rejected = Vec::new();
        for entry in entries {
            if !should_continue() {
                break;
            }
            match self.retry_one_dead_letter(run_file, entry)? {
                RetryEntryOutcome::Delivered => delivered.push(entry.delivery_id.clone()),
                RetryEntryOutcome::StillRejected(rejected) => still_rejected.push(rejected),
                RetryEntryOutcome::Early(status) => {
                    return Ok(RetryOutcome {
                        delivered,
                        still_rejected,
                        status,
                    });
                }
            }
        }
        let status = if still_rejected.is_empty() {
            Status::Complete
        } else {
            Status::CompleteWithRejections
        };
        Ok(RetryOutcome {
            delivered,
            still_rejected,
            status,
        })
    }

    fn ensure_probed_for_retry(&mut self) -> Result<(), Status> {
        if self.delivered.is_none() {
            match self.sink.probe(&self.run) {
                Ok(probe) => {
                    if let Some(run_epoch) = probe.superseded_by {
                        return Err(Status::Superseded { run_epoch });
                    }
                    self.class = Some(probe.class);
                    self.delivered = Some(probe.delivered);
                }
                Err(error) => return Err(self.failed(error)),
            }
        }
        Ok(())
    }

    fn retry_one_dead_letter(
        &mut self,
        run_file: &Connection,
        entry: &DeadLetter,
    ) -> rusqlite::Result<RetryEntryOutcome> {
        let key = match self.retry_key(run_file, entry)? {
            Ok(key) => key,
            Err(rejected) => return Ok(RetryEntryOutcome::StillRejected(rejected)),
        };
        let declared_schema = self.declared_schema(run_file, &entry.dataset)?;
        Ok(self.write_retried_dead_letter(entry, key, declared_schema))
    }

    /// Backfills every committed Record of `run_file` from Record 1 into this
    /// Sink (including a Sink configured after the Run ended) (ADR 0026).
    ///
    /// # Errors
    ///
    /// The run file's, when its Records cannot be read.
    pub fn backfill(&mut self, run_file: &Connection) -> rusqlite::Result<Status> {
        if self.class.is_none() || self.delivered.is_none() {
            match self.sink.probe(&self.run) {
                Ok(probe) => {
                    if let Some(run_epoch) = probe.superseded_by {
                        self.delivered = None;
                        return Ok(Status::Superseded { run_epoch });
                    }
                    self.class = Some(probe.class);
                }
                Err(error) => return Ok(self.failed(error)),
            }
        }
        self.delivered = Some(BTreeMap::new());
        self.deliver(run_file)
    }

    /// Redelivers a single delivery by its `delivery_id`
    /// (`<run_id>/<sink>/<dataset>/<number>`), preserving the exact same
    /// delivery ID so the destination can deduplicate (ADR 0026). Looks up
    /// `sink_dead_letters` first, then falls back to the Run's committed
    /// Dataset row.
    ///
    /// # Errors
    ///
    /// The run file's, when dead letters or Records cannot be read.
    pub fn redeliver(
        &mut self,
        run_file: &Connection,
        delivery_id: &str,
    ) -> rusqlite::Result<RedeliverOutcome> {
        if let Some(entry) = dead_letters::list(run_file, &self.sink_name)?
            .into_iter()
            .find(|entry| entry.delivery_id.as_str() == delivery_id)
        {
            let outcome = self.retry_dead_letters(run_file, &[entry])?;
            return Ok(RedeliverOutcome {
                found: true,
                delivered: !outcome.delivered.is_empty(),
                still_rejected: outcome.still_rejected.into_iter().next(),
                status: outcome.status,
            });
        }
        let Some((dataset, number)) = parse_delivery_target(delivery_id, &self.run.run_id) else {
            return Ok(RedeliverOutcome {
                found: false,
                delivered: false,
                still_rejected: None,
                status: Status::Complete,
            });
        };
        let page = goodfetch_dataset::read(
            run_file,
            Query {
                dataset: &dataset,
                after: number.saturating_sub(1),
                through: Some(number),
                wall: None,
            },
            1,
        )?;
        let Some(record) = page.into_iter().find(|r| r.number == number) else {
            return Ok(RedeliverOutcome {
                found: false,
                delivered: false,
                still_rejected: None,
                status: Status::Complete,
            });
        };
        let mut item = Delivered::new(
            &self.run.run_id,
            &self.sink_name,
            &dataset,
            record.number,
            record.committed_at,
            record.value,
        );
        item.delivery_id = DeliveryId::from_stored(delivery_id.to_owned());
        let entry = DeadLetter {
            sink: self.sink_name.clone(),
            delivery_id: item.delivery_id,
            run: self.run.clone(),
            dataset,
            number: item.number,
            committed_at: item.committed_at,
            value: item.value,
            reason: String::new(),
            attempts: 0,
        };
        let outcome = self.retry_dead_letters(run_file, &[entry])?;
        Ok(RedeliverOutcome {
            found: true,
            delivered: !outcome.delivered.is_empty(),
            still_rejected: outcome.still_rejected.into_iter().next(),
            status: outcome.status,
        })
    }
}

/// Outcome of retrying one dead-letter entry inside [`Driver::retry_dead_letters_while`].
enum RetryEntryOutcome {
    Delivered,
    StillRejected(DeadLetter),
    Early(Status),
}
