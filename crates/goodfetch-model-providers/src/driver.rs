//! The concrete Model driver (ADRs 0012, 0041, 0059, 0101 and 0129): owns
//! Effect-journal lookup and commit, bounded retries with pure backoff from
//! [`crate::classify::retry_delay_from_wait`], nested `timeout.model` /
//! enclosing deadlines, cancellation, Usage accounting, OpenTelemetry `GenAI`
//! spans and Run trace provenance above every [`ModelProvider`] adapter.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use futures_util::StreamExt as _;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::{Deadline, safe_end};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::ledger::Reservation;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::sync::Mutex;
use goodfetch_model_provider::{CallContext, ModelProvider};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::model::{
    ModelRequest, ModelResponse, ModelResponsePart, ModelUnavailableReason,
};
use goodfetch_protocol::run::ModelUsage;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::classify::{ModelFailure, retry_delay_from_wait};
use crate::journal::{JournalLookup, JournaledAnswer, ModelJournal, ModelJournalEntry};
use crate::usage::{
    finish_genai_span, genai_call_span, record_failed_attempt, record_provenance, record_tokens,
};

/// Default bounded attempt count for transient model failures (first attempt
/// plus two retries, spec #602).
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

/// Per-call context handed to [`ModelDriver::call`].
pub struct DriverCall<'a> {
    /// The live Run making the call.
    pub run: &'a RunIdentity,
    /// Worst-case reservation context passed to the provider.
    pub reservation: &'a Reservation,
    /// Per-attempt timeout (`timeout.model`), nested inside `enclosing_timeout`.
    pub attempt_timeout: Option<&'a Deadline>,
    /// Enclosing call timeout (`timeout.ai`), if any.
    pub enclosing_timeout: Option<&'a Deadline>,
    /// Monotonic start instant shared across an enclosing multi-turn operation
    /// (such as `compile_observe` + `source.observe` + provider setup). When
    /// `None`, `enclosing_timeout` starts when `ModelDriver::call` starts.
    pub enclosing_started: Option<Instant>,
    /// Cancellation token stopping retries and in-flight streams.
    pub cancellation: &'a CancellationToken,
    /// Optional deterministic key for Effect-journal deduplication across
    /// killed and resumed Runs.
    pub journal_key: Option<&'a str>,
}

/// Completed result from [`ModelDriver::call`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverAnswer {
    /// The provider's final response.
    pub response: ModelResponse,
    /// Usage accumulated across attempts of this call (zero when replayed from
    /// the Effect journal).
    pub usage: ModelUsage,
    /// True when the answer was reused from `effect_journal` without calling
    /// the provider.
    pub from_journal: bool,
}

/// Concrete model driver sitting above any [`ModelProvider`] implementation
/// (ADR 0129).
pub struct ModelDriver<P> {
    provider: P,
    clock: Clock,
    entropy: Mutex<Entropy>,
    max_attempts: u32,
    journal: Option<ModelJournal>,
    trace: Option<RunTrace>,
}

impl<P: fmt::Debug> fmt::Debug for ModelDriver<P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelDriver")
            .field("provider", &self.provider)
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

impl<P: ModelProvider> ModelDriver<P> {
    /// Builds a driver over `provider`, `clock` and `entropy` with
    /// [`DEFAULT_MAX_ATTEMPTS`] (3) attempts.
    #[must_use]
    pub fn new(provider: P, clock: Clock, entropy: Entropy) -> Self {
        Self {
            provider,
            clock,
            entropy: Mutex::new(entropy),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            journal: None,
            trace: None,
        }
    }

    /// Overrides the maximum attempts (clamped to at least 1).
    #[must_use]
    pub fn with_max_attempts(mut self, attempts: u32) -> Self {
        self.max_attempts = attempts.max(1);
        self
    }

    /// Attaches a [`ModelJournal`] so calls carrying `journal_key` persist
    /// their answer in `effect_journal` and replay after a kill/resume.
    #[must_use]
    pub fn with_journal(mut self, journal: ModelJournal) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Attaches a [`RunTrace`] so completed calls record Provenance entries.
    #[must_use]
    pub fn with_trace(mut self, trace: RunTrace) -> Self {
        self.trace = Some(trace);
        self
    }

    /// Borrows the underlying provider (useful for asserting recorded requests
    /// on [`goodfetch_scripted_model::ScriptedModel`] in tests).
    #[must_use]
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// Executes `request` through the driver: checks the Effect journal first,
    /// retries retryable failures with pure backoff from `Clock` and `Entropy`,
    /// enforces nested `timeout.model` and enclosing `timeout.ai` deadlines,
    /// accumulates Usage and emits a `GenAI` `tracing` span.
    ///
    /// # Errors
    ///
    /// Returns [`ModelFailure`] on unrecoverable provider errors, exhausted
    /// retries, Limit refusals, deadlines or cancellation.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight provider stream and leaves
    /// any open repeatable journal row incomplete so a resumed Run retries it.
    pub async fn call(
        &self,
        request: &ModelRequest,
        call: DriverCall<'_>,
    ) -> Result<DriverAnswer, ModelFailure> {
        let journal_entry = self.open_journal(&call).await?;
        if let JournalOpen::Replay(answer) = journal_entry {
            let span = genai_call_span(call.run.id(), &request.model, true);
            finish_genai_span(&span, None, 0, "journal");
            if let Some(trace) = &self.trace {
                record_provenance(
                    trace,
                    &request.model,
                    &ModelUsage::default(),
                    true,
                    Some(&answer.response.finish_reason),
                )
                .await;
            }
            return Ok(DriverAnswer {
                response: answer.response,
                usage: ModelUsage::default(),
                from_journal: true,
            });
        }
        let mut entry = match journal_entry {
            JournalOpen::Perform(entry) => Some(entry),
            JournalOpen::None => None,
            JournalOpen::Replay(_) => unreachable!("handled above"),
        };

        let span = genai_call_span(call.run.id(), &request.model, false);
        let outcome = self
            .execute_retries(request, &call, &mut entry, &span)
            .instrument(span.clone())
            .await;

        match outcome {
            Ok((response, usage)) => {
                if let Some(entry) = entry {
                    let stored = JournaledAnswer {
                        model: request.model.clone(),
                        response: response.clone(),
                        usage: usage.clone(),
                    };
                    entry
                        .complete(&stored)
                        .await
                        .map_err(|error| ModelFailure::Internal(error.to_string()))?;
                }
                if let Some(trace) = &self.trace {
                    record_provenance(
                        trace,
                        &request.model,
                        &usage,
                        false,
                        Some(&response.finish_reason),
                    )
                    .await;
                }
                Ok(DriverAnswer {
                    response,
                    usage,
                    from_journal: false,
                })
            }
            Err(failure) => {
                if let Some(entry) = entry {
                    entry.abandon().await;
                }
                Err(failure)
            }
        }
    }

    async fn open_journal(&self, call: &DriverCall<'_>) -> Result<JournalOpen, ModelFailure> {
        let (Some(journal), Some(key)) = (&self.journal, call.journal_key) else {
            return Ok(JournalOpen::None);
        };
        match journal.open(key).await {
            Ok(JournalLookup::Replay(answer)) => Ok(JournalOpen::Replay(answer)),
            Ok(JournalLookup::Perform(entry)) => Ok(JournalOpen::Perform(entry)),
            Err(error) => Err(ModelFailure::Internal(format!(
                "Effect journal open failed: {error}"
            ))),
        }
    }

    async fn execute_retries(
        &self,
        request: &ModelRequest,
        call: &DriverCall<'_>,
        entry: &mut Option<ModelJournalEntry>,
        span: &tracing::Span,
    ) -> Result<(ModelResponse, ModelUsage), ModelFailure> {
        let started = call.enclosing_started.unwrap_or_else(|| self.clock.now());
        let enclosing_end = call
            .enclosing_timeout
            .and_then(|d| safe_end(started, d.duration()));
        let mut usage = ModelUsage::default();

        for attempt in 1..=self.max_attempts {
            if call.cancellation.is_cancelled() {
                finish_genai_span(span, None, attempt, "cancelled");
                return Err(ModelFailure::Cancelled);
            }
            if let Some(end) = enclosing_end
                && self.clock.now() >= end
            {
                let err = enclosing_exceeded(
                    call.enclosing_timeout,
                    self.clock.now().saturating_duration_since(started),
                );
                finish_genai_span(span, None, attempt, "deadline_exceeded");
                return Err(ModelFailure::DeadlineExceeded(Box::new(err)));
            }
            if let Some(open_entry) = entry.as_mut() {
                open_entry
                    .mark_sent(&format!("model.call {}", request.model))
                    .await
                    .map_err(|error| ModelFailure::Internal(error.to_string()))?;
            }

            let attempt_started = self.clock.now();
            let attempt_result = self
                .run_single_attempt(request, call, attempt_started, enclosing_end)
                .await;

            match attempt_result {
                AttemptOutcome::Response(response) => {
                    record_tokens(&mut usage, &request.model, &response.usage);
                    if response.refusal.is_some() || response.finish_reason == "content_filter" {
                        finish_genai_span(span, Some(&response.usage), attempt, "declined");
                        return Err(ModelFailure::Declined {
                            model: request.model.clone(),
                            reason: response.refusal,
                        });
                    }
                    finish_genai_span(span, Some(&response.usage), attempt, "ok");
                    return Ok((response, usage));
                }
                AttemptOutcome::EnclosingDeadline => {
                    record_failed_attempt(&mut usage, &request.model);
                    let err = enclosing_exceeded(
                        call.enclosing_timeout,
                        self.clock.now().saturating_duration_since(started),
                    );
                    finish_genai_span(span, None, attempt, "deadline_exceeded");
                    return Err(ModelFailure::DeadlineExceeded(Box::new(err)));
                }
                AttemptOutcome::AttemptTimeout => {
                    record_failed_attempt(&mut usage, &request.model);
                    if attempt >= self.max_attempts {
                        let err = attempt_exceeded(
                            call.attempt_timeout,
                            self.clock.now().saturating_duration_since(attempt_started),
                        );
                        finish_genai_span(span, None, attempt, "deadline_exceeded");
                        return Err(ModelFailure::DeadlineExceeded(Box::new(err)));
                    }
                    self.sleep_backoff(attempt, None, enclosing_end, started, call)
                        .await?;
                }
                AttemptOutcome::Error(failure) => {
                    if !matches!(
                        failure,
                        ModelFailure::LimitReached(_)
                            | ModelFailure::LimitNotUnderstood(_)
                            | ModelFailure::Cancelled
                    ) {
                        record_failed_attempt(&mut usage, &request.model);
                    }
                    if !failure.is_retryable() || attempt >= self.max_attempts {
                        finish_genai_span(span, None, attempt, "error");
                        return Err(failure);
                    }
                    let wait = failure.retry_after();
                    self.sleep_backoff(attempt, wait, enclosing_end, started, call)
                        .await?;
                }
            }
        }

        unreachable!("attempt loop always returns on attempt == max_attempts")
    }

    async fn run_single_attempt(
        &self,
        request: &ModelRequest,
        call: &DriverCall<'_>,
        attempt_started: Instant,
        enclosing_end: Option<Instant>,
    ) -> AttemptOutcome {
        let attempt_end = call
            .attempt_timeout
            .and_then(|deadline| safe_end(attempt_started, deadline.duration()));
        let effective_end = match (attempt_end, enclosing_end) {
            (Some(a), Some(e)) => Some(a.min(e)),
            (Some(a), None) => Some(a),
            (None, Some(e)) => Some(e),
            (None, None) => None,
        };
        let effective_deadline = effective_end.map(|end| {
            let remaining = end.saturating_duration_since(attempt_started);
            let millis = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            if enclosing_end.is_some_and(|e| e == end) {
                Deadline::given(
                    &goodfetch_protocol::settings::TIMEOUT_AI,
                    millis,
                    goodfetch_protocol::settings::SettingsLayer::Run,
                )
            } else {
                Deadline::given(
                    &goodfetch_protocol::settings::TIMEOUT_MODEL,
                    millis,
                    goodfetch_protocol::settings::SettingsLayer::Run,
                )
            }
        });

        let attempt_cancel = call.cancellation.child_token();
        let ctx = CallContext {
            run: call.run,
            reservation: call.reservation,
            deadline: effective_deadline.as_ref(),
            cancellation: &attempt_cancel,
        };
        let work = collect_stream(self.provider.call(request, ctx), &request.model);
        tokio::pin!(work);

        let fired = if let Some(end) = effective_end {
            tokio::select! {
                biased;
                result = &mut work => return map_attempt_result(result, enclosing_end, self.clock.now()),
                () = call.cancellation.cancelled() => AttemptInterrupt::Cancelled,
                () = self.clock.sleep_until(end) => AttemptInterrupt::TimedOut(self.clock.now()),
            }
        } else {
            tokio::select! {
                biased;
                result = &mut work => return map_attempt_result(result, enclosing_end, self.clock.now()),
                () = call.cancellation.cancelled() => AttemptInterrupt::Cancelled,
            }
        };

        // Give cooperative providers (such as OpenAiCompatibleAdapter settling
        // RunCharging reservations) a brief window to finish cleanup before
        // dropping the future.
        attempt_cancel.cancel();
        let settle_grace = Duration::from_millis(50);
        tokio::select! {
            biased;
            _ = &mut work => {}
            () = self.clock.sleep(settle_grace) => {}
        }

        match fired {
            AttemptInterrupt::Cancelled => AttemptOutcome::Error(ModelFailure::Cancelled),
            AttemptInterrupt::TimedOut(at) => {
                if enclosing_end.is_some_and(|e| at >= e) {
                    AttemptOutcome::EnclosingDeadline
                } else {
                    AttemptOutcome::AttemptTimeout
                }
            }
        }
    }

    async fn sleep_backoff(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
        enclosing_end: Option<Instant>,
        started: Instant,
        call: &DriverCall<'_>,
    ) -> Result<(), ModelFailure> {
        let jitter = self.entropy.lock().next_u64();
        let delay = retry_delay_from_wait(attempt, retry_after, jitter);
        if let Some(end) = enclosing_end
            && safe_end(self.clock.now(), delay).is_none_or(|wake| wake >= end)
        {
            let err = enclosing_exceeded(
                call.enclosing_timeout,
                self.clock.now().saturating_duration_since(started),
            );
            return Err(ModelFailure::DeadlineExceeded(Box::new(err)));
        }
        tokio::select! {
            biased;
            () = call.cancellation.cancelled() => Err(ModelFailure::Cancelled),
            () = self.clock.sleep(delay) => Ok(()),
        }
    }
}

enum AttemptInterrupt {
    Cancelled,
    TimedOut(Instant),
}

fn map_attempt_result(
    result: Result<ModelResponse, ModelFailure>,
    enclosing_end: Option<Instant>,
    now: Instant,
) -> AttemptOutcome {
    match result {
        Ok(response) => AttemptOutcome::Response(response),
        Err(ModelFailure::DeadlineExceeded(_)) => {
            if enclosing_end.is_some_and(|e| now >= e) {
                AttemptOutcome::EnclosingDeadline
            } else {
                AttemptOutcome::AttemptTimeout
            }
        }
        Err(failure) => AttemptOutcome::Error(failure),
    }
}

enum JournalOpen {
    None,
    Replay(JournaledAnswer),
    Perform(ModelJournalEntry),
}

enum AttemptOutcome {
    Response(ModelResponse),
    AttemptTimeout,
    EnclosingDeadline,
    Error(ModelFailure),
}

async fn collect_stream(
    mut stream: futures_util::stream::BoxStream<
        '_,
        Result<ModelResponsePart, Box<dyn Error + Send + Sync>>,
    >,
    model: &str,
) -> Result<ModelResponse, ModelFailure> {
    let mut final_response = None;
    while let Some(part) = stream.next().await {
        match part {
            Ok(ModelResponsePart::Text { .. }) => {}
            Ok(ModelResponsePart::Done { response }) => {
                final_response = Some(response);
            }
            Err(error) => return Err(classify_provider_error(error, model)),
        }
    }
    final_response.ok_or_else(|| ModelFailure::Unavailable {
        model: model.to_owned(),
        reason: ModelUnavailableReason::Unreachable,
        retry_after: None,
        status: None,
        request_id: None,
    })
}

fn classify_provider_error(error: Box<dyn Error + Send + Sync>, model: &str) -> ModelFailure {
    match error.downcast::<ModelFailure>() {
        Ok(failure) => *failure,
        Err(_other) => ModelFailure::Unavailable {
            model: model.to_owned(),
            reason: ModelUnavailableReason::Unreachable,
            retry_after: None,
            status: None,
            request_id: None,
        },
    }
}

fn attempt_exceeded(timeout: Option<&Deadline>, elapsed: Duration) -> goodfetch_engine::CallError {
    let deadline = timeout
        .cloned()
        .unwrap_or_else(|| Deadline::declared(&goodfetch_protocol::settings::TIMEOUT_MODEL));
    deadline.exceeded(WaitedFor::ANSWER, elapsed)
}

fn enclosing_exceeded(
    timeout: Option<&Deadline>,
    elapsed: Duration,
) -> goodfetch_engine::CallError {
    let deadline = timeout
        .cloned()
        .unwrap_or_else(|| Deadline::declared(&goodfetch_protocol::settings::TIMEOUT_AI));
    deadline.exceeded(WaitedFor::ANSWER, elapsed)
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]

    use std::collections::BTreeMap;
    use std::time::{Duration, SystemTime};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::effect;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::ledger::Reservation;
    use goodfetch_engine::run_state::{RunState, RunStateOptions};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::model::{
        ModelContent, ModelMessage, ModelRequest, ModelTokens, ModelToolChoice,
        ModelUnavailableReason,
    };
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_AI, TIMEOUT_MODEL};
    use goodfetch_scripted_model::{Reply, ScriptedModel};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::{DriverCall, ModelDriver};
    use crate::classify::ModelFailure;
    use crate::journal::ModelJournal;
    use crate::test_run::with_live_run;

    fn sample_request() -> ModelRequest {
        ModelRequest {
            model: "lab/qwen3".to_owned(),
            messages: vec![ModelMessage::User {
                content: vec![ModelContent::Text {
                    text: "Find links".to_owned(),
                }],
            }],
            tools: Vec::new(),
            tool_choice: ModelToolChoice::Auto,
            response_schema: None,
            max_output_tokens: Some(128),
        }
    }

    fn fixed_time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000)
    }

    fn sample_tokens() -> ModelTokens {
        ModelTokens {
            input_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 12,
            reasoning_tokens: 0,
        }
    }

    /// Driver retries retryable `ModelFailure::Unavailable` with deterministic
    /// backoff from `Clock`/`Entropy` and counts all attempts in `ModelUsage`.
    /// Covers: story:9-76, error:model_unavailable
    #[test]
    fn driver_retries_transient_failure_and_counts_every_attempt() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(BTreeMap::new(), json!({}), |run| async move {
                let scripted = ScriptedModel::new([
                    Reply::error(ModelFailure::Unavailable {
                        model: "lab/qwen3".to_owned(),
                        reason: ModelUnavailableReason::RateLimited,
                        retry_after: Some(Duration::from_secs(2)),
                        status: Some(429),
                        request_id: None,
                    }),
                    Reply::text(r#"{"candidates":[]}"#, sample_tokens()),
                ]);
                let clock = run.identity.clock();
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let entropy = Entropy::seeded(7);
                let driver = ModelDriver::new(scripted, clock, entropy);
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();
                let timeout = Deadline::given(&TIMEOUT_MODEL, 5_000, SettingsLayer::Default);

                let before = clock.now();
                let answer = driver
                    .call(
                        &sample_request(),
                        DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: Some(&timeout),
                            enclosing_timeout: None,
                            enclosing_started: None,
                            cancellation: &cancel,
                            journal_key: None,
                        },
                    )
                    .await
                    .unwrap();

                assert_eq!(clock.now() - before, Duration::from_secs(2));
                assert!(!answer.from_journal);
                assert_eq!(answer.response.text, r#"{"candidates":[]}"#);
                assert_eq!(answer.usage.counts.calls, 2);
                assert_eq!(answer.usage.counts.tokens, 62);
                driver.provider().assert_done();
            })
            .await;
        });
    }

    /// Non-retryable failures (`Unauthorized`, `FundsExhausted`) fail fast on
    /// the first attempt without retrying (ADR 0101).
    #[test]
    fn driver_never_retries_non_retryable_failures() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(BTreeMap::new(), json!({}), |run| async move {
                for failure in [
                    ModelFailure::Unauthorized {
                        model: "lab/qwen3".to_owned(),
                        status: Some(401),
                        request_id: None,
                    },
                    ModelFailure::FundsExhausted {
                        model: "lab/qwen3".to_owned(),
                        status: Some(429),
                        request_id: None,
                    },
                ] {
                    let scripted = ScriptedModel::new([Reply::error(failure)]);
                    let clock = run.identity.clock();
                    #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                    let entropy = Entropy::seeded(11);
                    let driver = ModelDriver::new(scripted, clock, entropy);
                    let reservation = Reservation::default();
                    let cancel = CancellationToken::new();

                    let err = driver
                        .call(
                            &sample_request(),
                            DriverCall {
                                run: &run.identity,
                                reservation: &reservation,
                                attempt_timeout: None,
                                enclosing_timeout: None,
                                enclosing_started: None,
                                cancellation: &cancel,
                                journal_key: None,
                            },
                        )
                        .await
                        .unwrap_err();
                    assert!(!err.is_retryable());
                    assert_eq!(driver.provider().requests().len(), 1);
                    driver.provider().assert_done();
                }
            })
            .await;
        });
    }

    /// Enclosing `timeout.ai` stops backoff sleep before a retry that would
    /// outlast the enclosing deadline (ADR 0059 / 0101).
    #[test]
    fn enclosing_timeout_cuts_off_retry_backoff() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(BTreeMap::new(), json!({}), |run| async move {
                let scripted = ScriptedModel::new([Reply::error(ModelFailure::Unavailable {
                    model: "lab/qwen3".to_owned(),
                    reason: ModelUnavailableReason::RateLimited,
                    retry_after: Some(Duration::from_secs(10)),
                    status: Some(429),
                    request_id: None,
                })]);
                let clock = run.identity.clock();
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let entropy = Entropy::seeded(13);
                let driver = ModelDriver::new(scripted, clock, entropy);
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();
                let attempt = Deadline::given(&TIMEOUT_MODEL, 5_000, SettingsLayer::Default);
                let enclosing = Deadline::given(&TIMEOUT_AI, 2_000, SettingsLayer::Default);

                let err = driver
                    .call(
                        &sample_request(),
                        DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: Some(&attempt),
                            enclosing_timeout: Some(&enclosing),
                            enclosing_started: None,
                            cancellation: &cancel,
                            journal_key: None,
                        },
                    )
                    .await
                    .unwrap_err();
                assert!(matches!(err, ModelFailure::DeadlineExceeded(_)));
                driver.provider().assert_done();
            })
            .await;
        });
    }

    /// A model call journaled in `effect_journal` survives a simulated kill
    /// and resume of the Run's SQLite state: the resumed Run reuses the
    /// journaled answer without issuing a second provider call (ADR 0010 /
    /// issue 829).
    /// Covers: story:9-3, story:9-76
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "two-epoch run-state resume scenario testing journal write then replay"
    )]
    fn killed_and_resumed_run_reuses_journaled_model_answer() {
        goodfetch_test_support::runtime().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("run.sqlite");
            let db_path_first = db_path.clone();
            let db_path_second = db_path;

            // First Run: calls ScriptedModel once and journals the answer.
            with_live_run(BTreeMap::new(), json!({}), move |run| async move {
                let owner = TaskOwner::root(BlockingPolicy::Inline);
                let state = RunState::open(
                    db_path_first,
                    &RunStateOptions::default(),
                    vec![effect::TABLES],
                    1,
                    &owner,
                )
                .await
                .unwrap();
                #[expect(clippy::disallowed_methods, reason = "unit test clock (ADR 0059)")]
                let clock = Clock::paused(fixed_time());
                let masks = run.keys.secrets().mask().masks().clone();
                let journal = ModelJournal::new(state.clone(), clock, masks);
                let scripted = ScriptedModel::new([Reply::text(
                    r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"#,
                    sample_tokens(),
                )]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver =
                    ModelDriver::new(scripted, clock, Entropy::seeded(1)).with_journal(journal);
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let first = driver
                    .call(
                        &sample_request(),
                        DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: None,
                            enclosing_timeout: None,
                            enclosing_started: None,
                            cancellation: &cancel,
                            journal_key: Some("observe:step-1"),
                        },
                    )
                    .await
                    .unwrap();
                assert!(!first.from_journal);
                assert_eq!(first.usage.counts.calls, 1);
                driver.provider().assert_done();
                drop(driver);
                drop(state);
                owner.stop().await;
            })
            .await;

            // Resumed Run (epoch 2) with an EMPTY ScriptedModel: any model call
            // would panic with ScriptExhausted!
            with_live_run(BTreeMap::new(), json!({}), move |run| async move {
                let owner = TaskOwner::root(BlockingPolicy::Inline);
                let state = RunState::open(
                    db_path_second,
                    &RunStateOptions::default(),
                    vec![effect::TABLES],
                    2,
                    &owner,
                )
                .await
                .unwrap();
                #[expect(clippy::disallowed_methods, reason = "unit test clock (ADR 0059)")]
                let clock = Clock::paused(fixed_time());
                let masks = run.keys.secrets().mask().masks().clone();
                let journal = ModelJournal::new(state.clone(), clock, masks);
                let empty_script = ScriptedModel::new([]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver =
                    ModelDriver::new(empty_script, clock, Entropy::seeded(2)).with_journal(journal);
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let resumed = driver
                    .call(
                        &sample_request(),
                        DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: None,
                            enclosing_timeout: None,
                            enclosing_started: None,
                            cancellation: &cancel,
                            journal_key: Some("observe:step-1"),
                        },
                    )
                    .await
                    .unwrap();
                assert!(resumed.from_journal);
                assert_eq!(resumed.usage.counts.calls, 0);
                assert_eq!(
                    resumed.response.text,
                    r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"#
                );
                driver.provider().assert_done();
                drop(driver);
                drop(state);
                owner.stop().await;
            })
            .await;
        });
    }

    /// Passing `timeout = u64::MAX` ms never panics `Instant::add` on any
    /// platform (uses `safe_end` / `checked_add`).
    #[test]
    fn huge_timeout_does_not_panic_instant_add() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(BTreeMap::new(), json!({}), |run| async move {
                let scripted =
                    ScriptedModel::new([Reply::text(r#"{"candidates":[]}"#, sample_tokens())]);
                let clock = run.identity.clock();
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = ModelDriver::new(scripted, clock, Entropy::seeded(19));
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();
                let huge_attempt = Deadline::argument(&TIMEOUT_MODEL, u64::MAX).unwrap();
                let huge_enclosing = Deadline::argument(&TIMEOUT_AI, u64::MAX).unwrap();

                let answer = driver
                    .call(
                        &sample_request(),
                        DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: Some(&huge_attempt),
                            enclosing_timeout: Some(&huge_enclosing),
                            enclosing_started: Some(clock.now()),
                            cancellation: &cancel,
                            journal_key: None,
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(answer.response.text, r#"{"candidates":[]}"#);
                driver.provider().assert_done();
            })
            .await;
        });
    }
}
