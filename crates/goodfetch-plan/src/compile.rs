//! Pure `observe` compilation loop (ADRs 0082, 0091 and 0101; issue #829).
//!
//! Builds the structured-output [`ModelRequest`] matching the Proving ground's
//! `Form::Observe` (`{"candidates":[{"element","description"}]}`), runs up to
//! [`MAX_COMPILE_ATTEMPTS`] (3) resolve-or-feedback turns through
//! [`ModelDriver`], treats an empty `candidates` list as `Ok(empty)` (never an
//! error), and returns [`ModelFailure::OutputInvalid`] if every attempt fails
//! to parse or names unknown snapshot references.

use std::collections::HashSet;
use std::fmt::Write as _;

use goodfetch_engine::deadline::{Deadline, safe_end};
use goodfetch_engine::ledger::Reservation;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_model_provider::ModelProvider;
use goodfetch_model_providers::usage::merge_usage;
use goodfetch_model_providers::{DEFAULT_MAX_OUTPUT_TOKENS, DriverCall, ModelDriver, ModelFailure};
use goodfetch_page::locator::{LocatorRef, render};
use goodfetch_protocol::connection::{Form, WaitedFor};
use goodfetch_protocol::model::{ModelContent, ModelMessage, ModelRequest, ModelToolChoice};
use goodfetch_protocol::page::Locator;
use goodfetch_protocol::run::ModelUsage;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::observation::Observation;

/// Maximum resolve-or-feedback compilation attempts for one `observe` step
/// (ADR 0091; spec #602).
pub const MAX_COMPILE_ATTEMPTS: u32 = 3;

/// Maximum unknown element references listed verbatim in validation errors and
/// retry feedback so hallucinated lists never amplify prompt size.
const MAX_UNKNOWN_REFS_REPORTED: usize = 20;

/// Maximum characters of a malformed assistant reply echoed back into a retry
/// turn so oversized model replies cannot amplify retry prompts.
const MAX_RETRY_ASSISTANT_CHARS: usize = 1_024;

/// Maximum valid reference IDs listed in retry feedback (the full snapshot is
/// already present in turn 1's user message).
const MAX_FEEDBACK_ELEMENTS: usize = 64;

/// System instructions handed to the model for `page.observe` and
/// `locator.observe` (ADR 0091).
pub const OBSERVE_SYSTEM_PROMPT: &str = "\
You inspect a web page's accessibility snapshot and identify every element that matches the user's instruction.\n\
Return a JSON object with a single key `candidates`, an array of objects `{ \"element\", \"description\" }`:\n\
- `element`: the exact reference id from a `[ref=<id>]` marker in the snapshot (for example `e15`). Never invent references or CSS selectors.\n\
- `description`: a short plain-English explanation of why this element matches the instruction.\n\
Return `{ \"candidates\": [] }` when no element matches.";

/// Per-call execution parameters handed to [`compile_observe`].
pub struct CompileCall<'a> {
    /// The live Run making the call.
    pub run: &'a RunIdentity,
    /// Worst-case Usage reservation handle passed to the model provider.
    pub reservation: &'a Reservation,
    /// Per-attempt timeout (`timeout.model`), nested inside `enclosing_timeout`.
    pub attempt_timeout: Option<&'a Deadline>,
    /// Enclosing AI verb timeout (`timeout.ai`), if any.
    pub enclosing_timeout: Option<&'a Deadline>,
    /// Monotonic start instant shared across the whole `observe` call (including
    /// observation capture, provider setup, and every compile turn). Defaults to
    /// `call.run.clock().now()` when `None`.
    pub enclosing_started: Option<Instant>,
    /// Cancellation token stopping in-flight requests and retries.
    pub cancellation: &'a CancellationToken,
    /// Optional deterministic base key for Effect-journal deduplication across
    /// killed and resumed Runs. Each compilation turn appends `:a<attempt>`.
    pub journal_key: Option<&'a str>,
}

/// One resolved candidate element before caller-surface code rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledCandidate {
    /// Plain locator for the element on the observed page.
    pub locator: Locator,
    /// The model's description of why the element matches.
    pub description: String,
}

/// Outcome of compiling an `observe` instruction against an [`Observation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledObserve {
    /// Resolved candidate elements; empty when nothing fits.
    pub candidates: Vec<CompiledCandidate>,
    /// Combined Usage across all compilation and retry attempts (zero when
    /// replayed wholly from the Effect journal).
    pub usage: ModelUsage,
    /// True when every model turn in this compile replayed from `effect_journal`.
    pub from_journal: bool,
}

#[derive(Debug, Deserialize)]
struct RawObserveOutput {
    candidates: Vec<RawCandidate>,
}

#[derive(Debug, Deserialize)]
struct RawCandidate {
    element: String,
    description: String,
}

/// JSON Schema for `observe` structured output, matching the Proving ground's
/// `Form::Observe` (`{"candidates":[{"element","description"}]}`).
#[must_use]
pub fn observe_response_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["candidates"],
        "properties": {
            "candidates": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["element", "description"],
                    "properties": {
                        "element": { "type": "string" },
                        "description": { "type": "string" }
                    }
                }
            }
        }
    })
}

/// Builds the initial [`ModelRequest`] for `page.observe` or `locator.observe`
/// from `model`, `instruction` and `observation`.
#[must_use]
pub fn build_observe_request(
    model: &str,
    instruction: &str,
    observation: &Observation,
) -> ModelRequest {
    let mut user_prompt = String::new();
    let _ = writeln!(user_prompt, "URL: {}", observation.url);
    if let Some(scope) = &observation.scope {
        let rendered_scope = render(Form::Catalog, LocatorRef::of(scope), None);
        let _ = writeln!(user_prompt, "Scope: {rendered_scope}");
    }
    let _ = writeln!(user_prompt, "Instruction: {instruction}");
    user_prompt.push_str("\nAccessibility snapshot:\n");
    user_prompt.push_str(&observation.snapshot);

    ModelRequest {
        model: model.to_owned(),
        messages: vec![
            ModelMessage::System {
                text: OBSERVE_SYSTEM_PROMPT.to_owned(),
            },
            ModelMessage::User {
                content: vec![ModelContent::Text { text: user_prompt }],
            },
        ],
        tools: Vec::new(),
        tool_choice: ModelToolChoice::Auto,
        response_schema: Some(observe_response_schema()),
        max_output_tokens: Some(DEFAULT_MAX_OUTPUT_TOKENS),
    }
}

/// Compiles `instruction` against `observation` through `driver`, retrying
/// malformed JSON or unknown element references with corrective feedback up to
/// [`MAX_COMPILE_ATTEMPTS`] times.
///
/// An empty candidate list (`{"candidates":[]}`) is a valid answer and returns
/// `Ok` immediately without retrying.
///
/// # Errors
///
/// Returns [`ModelFailure`] when the driver fails (unrecoverable provider
/// error, Limit refusal, deadline, cancellation) or when all
/// [`MAX_COMPILE_ATTEMPTS`] attempts fail validation (`OutputInvalid`).
///
/// # Cancel safety
///
/// Dropping the future cancels any in-flight model attempt via `driver.call`.
pub async fn compile_observe<P: ModelProvider>(
    driver: &ModelDriver<P>,
    model: &str,
    instruction: &str,
    observation: &Observation,
    call: CompileCall<'_>,
) -> Result<CompiledObserve, ModelFailure> {
    let mut request = build_observe_request(model, instruction, observation);
    let mut total_usage = ModelUsage::default();
    let mut all_from_journal = true;
    let clock = call.run.clock();
    let started = call.enclosing_started.unwrap_or_else(|| clock.now());
    let enclosing_end = call
        .enclosing_timeout
        .and_then(|deadline| safe_end(started, deadline.duration()));

    for attempt in 1..=MAX_COMPILE_ATTEMPTS {
        if let (Some(deadline), Some(end)) = (call.enclosing_timeout, enclosing_end)
            && clock.now() >= end
        {
            return Err(ModelFailure::DeadlineExceeded(Box::new(deadline.exceeded(
                WaitedFor::ANSWER,
                clock.now().saturating_duration_since(started),
            ))));
        }
        let attempt_key = call.journal_key.map(|base| format!("{base}:a{attempt}"));
        let answer = driver
            .call(
                &request,
                DriverCall {
                    run: call.run,
                    reservation: call.reservation,
                    attempt_timeout: call.attempt_timeout,
                    enclosing_timeout: call.enclosing_timeout,
                    enclosing_started: Some(started),
                    cancellation: call.cancellation,
                    journal_key: attempt_key.as_deref(),
                },
            )
            .await?;

        merge_usage(&mut total_usage, &answer.usage);
        all_from_journal &= answer.from_journal;

        match validate_and_resolve(&answer.response.text, observation) {
            Ok(candidates) => {
                return Ok(CompiledObserve {
                    candidates,
                    usage: total_usage,
                    from_journal: all_from_journal,
                });
            }
            Err(problem) => {
                if attempt >= MAX_COMPILE_ATTEMPTS {
                    return Err(ModelFailure::OutputInvalid {
                        model: model.to_owned(),
                        attempts: MAX_COMPILE_ATTEMPTS,
                        last_problem: problem,
                    });
                }
                let feedback = build_feedback(&problem, observation);
                request.messages.push(ModelMessage::Assistant {
                    text: truncate_chars(&answer.response.text, MAX_RETRY_ASSISTANT_CHARS),
                    tool_calls: Vec::new(),
                });
                request.messages.push(ModelMessage::User {
                    content: vec![ModelContent::Text { text: feedback }],
                });
            }
        }
    }

    unreachable!("compile loop always returns on attempt == MAX_COMPILE_ATTEMPTS")
}

fn validate_and_resolve(
    raw_text: &str,
    observation: &Observation,
) -> Result<Vec<CompiledCandidate>, String> {
    let parsed: RawObserveOutput = serde_json::from_str(raw_text)
        .map_err(|error| format!("response was not valid JSON matching the schema: {error}"))?;

    if parsed.candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut resolved = Vec::with_capacity(parsed.candidates.len());
    let mut unknown_seen: HashSet<String> = HashSet::new();
    let mut unknown_sample: Vec<String> = Vec::new();
    for candidate in parsed.candidates {
        if let Some(locator) = observation.elements.get(&candidate.element) {
            resolved.push(CompiledCandidate {
                locator: locator.clone(),
                description: candidate.description,
            });
        } else if unknown_seen.insert(candidate.element.clone())
            && unknown_sample.len() < MAX_UNKNOWN_REFS_REPORTED
        {
            unknown_sample.push(truncate_chars(&candidate.element, 64));
        }
    }

    if !unknown_seen.is_empty() {
        let omitted = unknown_seen.len().saturating_sub(unknown_sample.len());
        let suffix = if omitted > 0 {
            format!(" (+{omitted} more)")
        } else {
            String::new()
        };
        return Err(format!(
            "unknown element reference(s) not present in the snapshot: {}{suffix}",
            unknown_sample.join(", ")
        ));
    }

    Ok(resolved)
}

fn build_feedback(problem: &str, observation: &Observation) -> String {
    let available = if observation.elements.is_empty() {
        "(none — return {\"candidates\":[]})".to_owned()
    } else {
        let total = observation.elements.len();
        let sample: Vec<&str> = observation
            .elements
            .keys()
            .take(MAX_FEEDBACK_ELEMENTS)
            .map(String::as_str)
            .collect();
        if total > sample.len() {
            format!(
                "{}, … ({total} total refs in snapshot above)",
                sample.join(", ")
            )
        } else {
            sample.join(", ")
        }
    };
    format!(
        "Your previous response could not be used: {problem}.\n\
         Return a JSON object `{{\"candidates\":[{{\"element\":\"<ref>\",\"description\":\"...\"}}]}}` \
         using only exact reference ids from the snapshot ({available}), or `{{\"candidates\":[]}}` if nothing fits."
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}… (truncated)")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::ledger::Reservation;
    use goodfetch_model_providers::{ModelDriver, ModelFailure};
    use goodfetch_protocol::model::{ModelMessage, ModelTokens};
    use goodfetch_protocol::page::{Locator, PageId};
    use goodfetch_scripted_model::{Reply, ScriptedModel};
    use tokio_util::sync::CancellationToken;

    use super::{
        CompileCall, MAX_COMPILE_ATTEMPTS, build_observe_request, compile_observe,
        observe_response_schema,
    };
    use crate::observation::Observation;
    use crate::observe::test_support::with_live_run;

    fn sample_observation(scoped: bool) -> Observation {
        let page_id = PageId("page-1".to_owned());
        let mut elements = BTreeMap::new();
        elements.insert(
            "e1".to_owned(),
            Locator::new(page_id.clone(), "a[href='/login']"),
        );
        elements.insert(
            "e2".to_owned(),
            Locator::new(page_id.clone(), "button#book-demo"),
        );
        Observation {
            page_id: page_id.clone(),
            url: "https://shop.test/".to_owned(),
            scope: scoped.then(|| Locator::new(page_id, "nav.primary")),
            snapshot: "\
- navigation \"Primary\" [ref=e0]
  - link \"Sign in\" [ref=e1]
  - button \"Book the demo\" [ref=e2]"
                .to_owned(),
            elements,
        }
    }

    fn tokens(input: u64, output: u64) -> ModelTokens {
        ModelTokens {
            input_tokens: input,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: output,
            reasoning_tokens: 0,
        }
    }

    /// Snapshot of the complete `ModelRequest` handed to a provider for
    /// `page.observe` (system instructions, user prompt, `Form::Observe`
    /// structured-output schema).
    #[test]
    fn observe_model_request_matches_snapshot() {
        let obs = sample_observation(false);
        let request = build_observe_request("lab/qwen3", "Find the sign-in link", &obs);
        let rendered = serde_json::to_string_pretty(&request).unwrap();
        insta::assert_snapshot!("observe_model_request", rendered);

        // Verify Proving ground Form::Observe compatibility.
        let schema = observe_response_schema();
        assert!(schema["properties"].get("candidates").is_some());
        assert!(
            schema["properties"]["candidates"]["items"]["properties"]
                .get("element")
                .is_some()
        );
        assert!(
            schema["properties"]["candidates"]["items"]["properties"]
                .get("description")
                .is_some()
        );
    }

    /// Valid structured output resolves element references into plain
    /// `Locator`s and accumulates `ModelUsage`.
    /// Covers: story:9-76
    #[test]
    fn compile_observe_resolves_valid_candidates() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(|run| async move {
                let obs = sample_observation(false);
                let scripted = ScriptedModel::new([Reply::text(
                    r#"{"candidates":[{"element":"e1","description":"Primary sign in link"}]}"#,
                    tokens(80, 20),
                )]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = ModelDriver::new(scripted, run.identity.clock(), Entropy::seeded(1));
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let compiled = compile_observe(
                    &driver,
                    "lab/qwen3",
                    "Find the sign-in link",
                    &obs,
                    CompileCall {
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
                .unwrap();

                assert!(!compiled.from_journal);
                assert_eq!(compiled.candidates.len(), 1);
                assert_eq!(
                    compiled.candidates[0].locator,
                    Locator::new(PageId("page-1".to_owned()), "a[href='/login']")
                );
                assert_eq!(compiled.candidates[0].description, "Primary sign in link");
                assert_eq!(compiled.usage.counts.calls, 1);
                assert_eq!(compiled.usage.counts.tokens, 100);
                driver.provider().assert_done();
            })
            .await;
        });
    }

    /// An empty candidate array (`{"candidates":[]}`) is `Ok(empty)` on the
    /// first attempt and never treated as an error (ADR 0091).
    #[test]
    fn compile_observe_treats_empty_candidates_as_ok_empty() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(|run| async move {
                let obs = sample_observation(true);
                let scripted =
                    ScriptedModel::new([Reply::text(r#"{"candidates":[]}"#, tokens(60, 5))]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = ModelDriver::new(scripted, run.identity.clock(), Entropy::seeded(2));
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let compiled = compile_observe(
                    &driver,
                    "lab/qwen3",
                    "Find the checkout button",
                    &obs,
                    CompileCall {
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
                .unwrap();

                assert_eq!(compiled.candidates, Vec::new());
                assert_eq!(compiled.usage.counts.calls, 1);
                assert_eq!(driver.provider().requests().len(), 1);
                driver.provider().assert_done();
            })
            .await;
        });
    }

    /// Malformed JSON and unknown snapshot references feed corrective messages
    /// back into the conversation and succeed when a later attempt resolves.
    #[test]
    fn compile_observe_retries_with_feedback_on_bad_json_and_unknown_ref() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(|run| async move {
                let obs = sample_observation(false);
                let scripted = ScriptedModel::new([
                    Reply::text("not json at all", tokens(50, 5)),
                    Reply::text(
                        r#"{"candidates":[{"element":"e99","description":"Hallucinated"}]}"#,
                        tokens(70, 10),
                    ),
                    Reply::text(
                        r#"{"candidates":[{"element":"e2","description":"Book demo CTA"}]}"#,
                        tokens(90, 15),
                    ),
                ]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = ModelDriver::new(scripted, run.identity.clock(), Entropy::seeded(3));
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let compiled = compile_observe(
                    &driver,
                    "lab/qwen3",
                    "Find the demo button",
                    &obs,
                    CompileCall {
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
                .unwrap();

                assert_eq!(compiled.candidates.len(), 1);
                assert_eq!(
                    compiled.candidates[0].locator,
                    Locator::new(PageId("page-1".to_owned()), "button#book-demo")
                );
                assert_eq!(compiled.usage.counts.calls, 3);
                assert_eq!(compiled.usage.counts.tokens, 55 + 80 + 105);

                let requests = driver.provider().requests();
                assert_eq!(requests.len(), 3);
                // Turn 3 carries feedback naming the hallucinated ref `e99`.
                let last_msg = requests[2].messages.last().unwrap();
                let ModelMessage::User { content } = last_msg else {
                    panic!("expected trailing feedback user message");
                };
                let text = format!("{content:?}");
                assert!(text.contains("e99"), "feedback should name e99: {text}");
                assert!(text.contains("e1") && text.contains("e2"));
                driver.provider().assert_done();
            })
            .await;
        });
    }

    /// Three consecutive unresolvable responses fail with
    /// `ModelFailure::OutputInvalid` reporting `attempts == 3`.
    #[test]
    fn compile_observe_fails_with_output_invalid_after_three_attempts() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(|run| async move {
                let obs = sample_observation(false);
                let scripted = ScriptedModel::new([
                    Reply::text(
                        r#"{"candidates":[{"element":"e404","description":"Missing 1"}]}"#,
                        tokens(40, 10),
                    ),
                    Reply::text(
                        r#"{"candidates":[{"element":"e405","description":"Missing 2"}]}"#,
                        tokens(50, 10),
                    ),
                    Reply::text(
                        r#"{"candidates":[{"element":"e406","description":"Missing 3"}]}"#,
                        tokens(60, 10),
                    ),
                ]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = ModelDriver::new(scripted, run.identity.clock(), Entropy::seeded(4));
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let err = compile_observe(
                    &driver,
                    "lab/qwen3",
                    "Find something",
                    &obs,
                    CompileCall {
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

                match err {
                    ModelFailure::OutputInvalid {
                        model,
                        attempts,
                        last_problem,
                    } => {
                        assert_eq!(model, "lab/qwen3");
                        assert_eq!(attempts, MAX_COMPILE_ATTEMPTS);
                        assert!(last_problem.contains("e406"));
                    }
                    other => panic!("expected OutputInvalid, got {other:?}"),
                }
                driver.provider().assert_done();
            })
            .await;
        });
    }

    /// `compile_observe` shares ONE absolute enclosing deadline across all
    /// retry turns rather than resetting `timeout.ai` per turn, and caps
    /// unknown references + echoed assistant text + feedback ref lists.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end compile_observe test exercising feedback bounds and shared enclosing deadline"
    )]
    fn compile_observe_bounds_enclosing_deadline_and_retry_feedback_size() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(|run| async move {
                // Build a large observation (200 elements) and a huge hallucinated reply.
                let page_id = PageId("page-1".to_owned());
                let mut elements = BTreeMap::new();
                for i in 0..200 {
                    elements.insert(
                        format!("e{i}"),
                        Locator::new(page_id.clone(), format!("#item-{i}")),
                    );
                }
                let obs = Observation {
                    page_id,
                    url: "https://shop.test/big".to_owned(),
                    scope: None,
                    snapshot: "snapshot".to_owned(),
                    elements,
                };
                let mut bad_candidates = Vec::new();
                for i in 0..500 {
                    bad_candidates.push(serde_json::json!({
                        "element": format!("bad_{i}"),
                        "description": "x".repeat(20)
                    }));
                }
                let huge_bad_reply =
                    serde_json::json!({ "candidates": bad_candidates }).to_string();

                let scripted = ScriptedModel::new([
                    Reply::text(&huge_bad_reply, tokens(100, 100)),
                    Reply::text(
                        r#"{"candidates":[{"element":"e1","description":"First item"}]}"#,
                        tokens(100, 20),
                    ),
                ]);
                let clock = run.identity.clock();
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = ModelDriver::new(scripted, clock, Entropy::seeded(9));
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();

                let compiled = compile_observe(
                    &driver,
                    "lab/qwen3",
                    "Find first item",
                    &obs,
                    CompileCall {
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
                .unwrap();
                assert_eq!(compiled.candidates.len(), 1);

                let requests = driver.provider().requests();
                assert_eq!(requests.len(), 2);
                // Turn 2's echoed assistant text and feedback must be bounded.
                let ModelMessage::Assistant { text, .. } = &requests[1].messages[2] else {
                    panic!("expected assistant message at index 2");
                };
                assert!(
                    text.len() < 2_048,
                    "assistant echo must be truncated, got {} bytes",
                    text.len()
                );
                let ModelMessage::User { content } = &requests[1].messages[3] else {
                    panic!("expected feedback user message at index 3");
                };
                let feedback = format!("{content:?}");
                assert!(
                    feedback.contains("total refs in snapshot above"),
                    "feedback must cap element list: {feedback}"
                );
                assert!(
                    feedback.contains("+480 more"),
                    "unknown ref report must cap at 20: {feedback}"
                );

                // Verify expired shared enclosing_started rejects turn 1 immediately.
                let empty = ScriptedModel::new([]);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let expired_driver = ModelDriver::new(empty, clock, Entropy::seeded(10));
                let started = clock.now();
                clock.sleep(std::time::Duration::from_millis(200)).await;
                let enclosing = goodfetch_engine::deadline::Deadline::given(
                    &goodfetch_protocol::settings::TIMEOUT_AI,
                    100,
                    goodfetch_protocol::settings::SettingsLayer::Run,
                );
                let err = compile_observe(
                    &expired_driver,
                    "lab/qwen3",
                    "Too late",
                    &obs,
                    CompileCall {
                        run: &run.identity,
                        reservation: &reservation,
                        attempt_timeout: None,
                        enclosing_timeout: Some(&enclosing),
                        enclosing_started: Some(started),
                        cancellation: &cancel,
                        journal_key: None,
                    },
                )
                .await
                .unwrap_err();
                assert!(matches!(err, ModelFailure::DeadlineExceeded(_)));
                expired_driver.provider().assert_done();
            })
            .await;
        });
    }
}
