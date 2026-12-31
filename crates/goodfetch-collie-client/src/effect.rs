//! Declared Effects (ADRs 0106 and 0112): `run.effect(key, body)` wraps a
//! block that changes the world outside, keeping its JSON output in the Run's
//! Effect journal under `key`. On a restart under the same Run ID, the journal
//! returns that output instead of running the body again. A body that sent
//! something and did not return leaves the Effect uncertain (`effect_uncertain`)
//! until a person reconciles it, unless declared `repeatable`.

use std::any::Any;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::pin::Pin;
use std::time::SystemTime;

use goodfetch_protocol::effect::{
    EFFECT_CLOSE, EFFECT_OPEN, EffectCloseParams, EffectClosed, EffectOpenParams, EffectOpened,
    EffectOutcome,
};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::run::RunId;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{BoxError, Error};
use crate::generated::handles::Run;
use crate::host::Host;

/// Context passed by value to a declared Effect's body (ADRs 0106 and 0112).
///
/// Carries the Effect's `key` and its deterministic `idempotency_key`, which
/// stays the same on every attempt and resume of this Effect on any machine
/// and differs in every Run and install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effect {
    key: String,
    idempotency_key: String,
}

impl Effect {
    pub(crate) fn new(key: String, idempotency_key: String) -> Self {
        Self {
            key,
            idempotency_key,
        }
    }

    /// The Effect key the program chose.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// An opaque key, the same on every attempt and resume of this Effect on
    /// any machine and different in every Run and install, for the body to
    /// send as a site's `Idempotency-Key` header.
    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

/// What a declared Effect answered (ADR 0106): where the answer came from,
/// with an output only when the Effect was performed now or answered from the
/// Effect journal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use = "an EffectResult says whether the Effect ran, came from the journal or was reconciled"]
pub enum EffectResult<T> {
    /// The body ran now, and the Effect journal kept its output.
    Performed {
        /// What the body returned.
        output: T,
        /// When it was performed.
        performed_at: SystemTime,
    },
    /// An earlier attempt or start performed the Effect: the body did not run,
    /// and the Effect journal returned the output it kept.
    Journal {
        /// What the earlier body returned.
        output: T,
        /// When it was performed.
        performed_at: SystemTime,
    },
    /// A person answered "it happened" (ADR 0029): the body did not run, and
    /// no output is known.
    Reconciled {
        /// Who answered.
        reconciled_by: String,
        /// When they answered.
        reconciled_at: SystemTime,
    },
    /// A source a newer engine sent that this SDK does not know (ADR 0079).
    Unknown {
        /// The `answer` string the engine sent.
        source: String,
        /// The raw JSON object the engine sent.
        raw: Value,
    },
}

impl<T> EffectResult<T> {
    /// The body's output when the Effect was `Performed` or answered from
    /// `Journal`, and `None` when `Reconciled` or `Unknown`.
    #[must_use]
    pub fn output(&self) -> Option<&T> {
        match self {
            Self::Performed { output, .. } | Self::Journal { output, .. } => Some(output),
            Self::Reconciled { .. } | Self::Unknown { .. } => None,
        }
    }
}

/// Phantom markers tying [`DeclareEffect`]'s lifetime and type parameters.
type DeclareMarkers<'a, Fut, T, E> = PhantomData<fn() -> (&'a (), Fut, T, E)>;

/// A declared Effect (`run.effect`), which awaiting runs (ADRs 0106 and 0112).
/// Nothing is sent until it is awaited.
#[must_use = "an Effect is declared only when it is awaited"]
pub struct DeclareEffect<'a, F, Fut, T, E> {
    host: Host<RunId>,
    key: String,
    body: F,
    repeatable: bool,
    _markers: DeclareMarkers<'a, Fut, T, E>,
}

impl<F, Fut, T, E> DeclareEffect<'_, F, Fut, T, E> {
    /// Declares the body safe to run again (ADR 0106): a body that sent
    /// something and did not return then propagates its original error and
    /// runs again at its next declaration instead of leaving the Effect
    /// uncertain.
    pub fn repeatable(mut self) -> Self {
        self.repeatable = true;
        self
    }
}

impl<'a, F, Fut, T, E> IntoFuture for DeclareEffect<'a, F, Fut, T, E>
where
    F: FnOnce(Effect) -> Fut + Send + 'a,
    Fut: Future<Output = Result<T, E>> + Send + 'a,
    T: Serialize + DeserializeOwned + Send + 'static,
    E: From<Error> + Into<BoxError> + Send + 'static,
{
    type Output = Result<EffectResult<T>, E>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<EffectResult<T>, E>> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            crate::markers::warn_operation(EFFECT_OPEN.name);
            crate::markers::warn_operation(EFFECT_CLOSE.name);
            let run_id = self.host.id().clone();
            let opened: Value = self
                .host
                .call(
                    EFFECT_OPEN.name,
                    EffectOpenParams {
                        run_id: run_id.clone(),
                        key: self.key.clone(),
                        repeatable: self.repeatable,
                        attempt: None,
                    },
                )
                .await
                .map_err(E::from)?;

            let (entry, idempotency_key) = match decode_opened(opened).map_err(E::from)? {
                OpenedAction::Perform {
                    entry,
                    idempotency_key,
                } => (entry, idempotency_key),
                OpenedAction::Done(result) => return Ok(result),
            };

            let effect = Effect::new(self.key.clone(), idempotency_key);
            let mut guard = CutShortGuard::armed(self.host.clone(), run_id.clone(), entry.clone());
            let body_result = (self.body)(effect).await;
            guard.disarm();

            settle_body(&self.host, run_id, &self.key, entry, body_result).await
        })
    }
}

/// Closes `entry` after the Effect's body returned `body_result`.
async fn settle_body<T, E>(
    host: &Host<RunId>,
    run_id: RunId,
    key: &str,
    entry: String,
    body_result: Result<T, E>,
) -> Result<EffectResult<T>, E>
where
    T: Serialize,
    E: From<Error> + Into<BoxError> + 'static,
{
    let (outcome, plan) = plan_settle(key, body_result);
    let close_result: Result<EffectClosed, Error> = host
        .call(
            EFFECT_CLOSE.name,
            EffectCloseParams {
                run_id,
                entry,
                outcome,
            },
        )
        .await;
    plan.finish(key, close_result)
}

/// Prepared settlement state shared by async [`DeclareEffect`] and
/// [`crate::blocking::DeclareEffect`] after the Effect body ends.
pub(crate) enum SettlePlan<T, E> {
    Returned(T),
    NonJson(Error),
    Failed { error: E, cut_short: bool },
}

/// Computes the `effect.close` wire outcome and deferred finalizer for
/// `body_result` without requiring `E: Send`.
pub(crate) fn plan_settle<T: Serialize, E: 'static>(
    key: &str,
    body_result: Result<T, E>,
) -> (EffectOutcome, SettlePlan<T, E>) {
    match body_result {
        Ok(value) => match serde_json::to_value(&value) {
            Ok(json_output) => (
                EffectOutcome::Returned {
                    output: Some(json_output),
                },
                SettlePlan::Returned(value),
            ),
            Err(serde_error) => (
                EffectOutcome::Threw,
                SettlePlan::NonJson(Error::effect_output_invalid(
                    key,
                    &serde_error.to_string(),
                    None,
                )),
            ),
        },
        Err(error) => {
            let cut_short = is_cut_short(&error);
            let outcome = if cut_short {
                EffectOutcome::CutShort
            } else {
                EffectOutcome::Threw
            };
            (outcome, SettlePlan::Failed { error, cut_short })
        }
    }
}

impl<T, E: From<Error> + Into<BoxError>> SettlePlan<T, E> {
    /// Finalizes the Effect given the `effect.close` reply or transport error.
    pub(crate) fn finish(
        self,
        key: &str,
        close_result: Result<EffectClosed, Error>,
    ) -> Result<EffectResult<T>, E> {
        match self {
            Self::Returned(value) => {
                let closed = close_result.map_err(E::from)?;
                finish_returned(key, value, closed).map_err(E::from)
            }
            Self::NonJson(output_error) => {
                let closed = close_result.map_err(E::from)?;
                settle_non_json(output_error, closed)
            }
            Self::Failed { error, cut_short } => settle_error(error, cut_short, close_result),
        }
    }
}

/// Maps `effect.close`'s answer after a non-JSON output error.
fn settle_non_json<T, E: From<Error>>(
    output_error: Error,
    closed: EffectClosed,
) -> Result<EffectResult<T>, E> {
    match closed {
        EffectClosed::Uncertain { effect, .. } => Err(E::from(Error::effect_uncertain(
            &effect,
            Some(output_error.into()),
        ))),
        EffectClosed::Dropped { .. } | EffectClosed::Done { .. } => Err(E::from(output_error)),
    }
}

/// Maps `effect.close`'s answer after a body returned `Err(error)`.
fn settle_error<T, E: From<Error> + Into<BoxError>>(
    error: E,
    cut_short: bool,
    close_result: Result<EffectClosed, Error>,
) -> Result<EffectResult<T>, E> {
    if cut_short {
        // A cancelled body propagates its original error unchanged (ADRs 0080, 0106).
        return Err(error);
    }
    match close_result.map_err(E::from)? {
        EffectClosed::Uncertain { effect, .. } => {
            let boxed: BoxError = error.into();
            // Custom error wrappers (e.g. `thiserror` enums or `anyhow::Error`)
            // cannot be downcast to `dyn Error` before `error.into()`, so check
            // their source chain here before wrapping in `effect_uncertain`.
            if let Some(cancel) = find_cut_short_error(boxed.as_ref()) {
                return Err(E::from(cancel.clone_without_source()));
            }
            Err(E::from(Error::effect_uncertain(&effect, Some(boxed))))
        }
        EffectClosed::Dropped { .. } | EffectClosed::Done { .. } => Err(error),
    }
}

/// Maps `effect.close`'s answer for a body that returned `value` into an
/// [`EffectResult`] or an SDK [`Error`].
fn finish_returned<T>(key: &str, value: T, closed: EffectClosed) -> Result<EffectResult<T>, Error> {
    match closed {
        EffectClosed::Done { performed_at } => Ok(EffectResult::Performed {
            output: value,
            performed_at,
        }),
        EffectClosed::Uncertain { effect, cause } => {
            let source = cause.as_deref().map(|code| {
                if code == "effect_output_invalid" {
                    BoxError::from(Error::effect_output_invalid(
                        key,
                        "output exceeded `effect.output.max_size`",
                        None,
                    ))
                } else {
                    BoxError::from(code.to_owned())
                }
            });
            Err(Error::effect_uncertain(&effect, source))
        }
        EffectClosed::Dropped { .. } => Err(Error::effect_output_invalid(
            key,
            "the engine dropped the Effect entry",
            None,
        )),
    }
}

/// Decoded outcome of `effect.open` before running a body.
pub(crate) enum OpenedAction<T> {
    Perform {
        entry: String,
        idempotency_key: String,
    },
    Done(EffectResult<T>),
}

/// Decodes `effect.open`'s raw JSON reply, preserving unknown `answer` values
/// as [`EffectResult::Unknown`] (ADR 0079).
pub(crate) fn decode_opened<T: DeserializeOwned>(raw: Value) -> Result<OpenedAction<T>, Error> {
    let answer = raw
        .get("answer")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match answer.as_str() {
        "perform" | "journal" | "reconciled" => {
            let opened: EffectOpened = serde_json::from_value(raw).map_err(Error::shape)?;
            match opened {
                EffectOpened::Perform {
                    entry,
                    idempotency_key,
                } => Ok(OpenedAction::Perform {
                    entry,
                    idempotency_key,
                }),
                EffectOpened::Journal {
                    output,
                    performed_at,
                } => {
                    let value = serde_json::from_value(output.unwrap_or(Value::Null))
                        .map_err(Error::shape)?;
                    Ok(OpenedAction::Done(EffectResult::Journal {
                        output: value,
                        performed_at,
                    }))
                }
                EffectOpened::Reconciled {
                    reconciled_by,
                    reconciled_at,
                } => Ok(OpenedAction::Done(EffectResult::Reconciled {
                    reconciled_by,
                    reconciled_at,
                })),
            }
        }
        _ => Ok(OpenedAction::Done(EffectResult::Unknown {
            source: answer,
            raw,
        })),
    }
}

/// Whether `error` represents a cancellation or attempt end whose original
/// error must propagate unchanged rather than wrapping in `effect_uncertain`.
pub(crate) fn is_cut_short<E: 'static>(error: &E) -> bool {
    let any = error as &dyn Any;
    if let Some(sdk_error) = any.downcast_ref::<Error>() {
        return find_cut_short_error(sdk_error).is_some();
    }
    if let Some(boxed) = any.downcast_ref::<BoxError>() {
        return find_cut_short_error(boxed.as_ref()).is_some();
    }
    false
}

fn find_cut_short_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Error> {
    if let Some(sdk_error) = error.downcast_ref::<Error>()
        && is_cut_short_code(sdk_error.code())
    {
        return Some(sdk_error);
    }
    error.source().and_then(find_cut_short_error)
}

fn is_cut_short_code(code: ErrorCode) -> bool {
    code == ErrorCode::CALL_CANCELLED || code.as_str() == "attempt_ended"
}

/// Sends `effect.close` with `cut_short` if the enclosing `DeclareEffect`
/// future is dropped or a blocking body unwinds while the Effect is open.
pub(crate) struct CutShortGuard {
    armed: Option<(Host<RunId>, RunId, String)>,
}

impl CutShortGuard {
    pub(crate) fn armed(host: Host<RunId>, run_id: RunId, entry: String) -> Self {
        Self {
            armed: Some((host, run_id, entry)),
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = None;
    }
}

impl Drop for CutShortGuard {
    fn drop(&mut self) {
        if let Some((host, run_id, entry)) = self.armed.take() {
            host.send_and_forget(
                EFFECT_CLOSE.name,
                &EffectCloseParams {
                    run_id,
                    entry,
                    outcome: EffectOutcome::CutShort,
                },
            );
        }
    }
}

impl Run {
    /// Undeclared calls run again whenever the code runs again (ADR 0003). Name
    /// the Run with a fixed Run ID when declaring Effects so a restart finds
    /// them in the Effect journal.
    ///
    /// Declares an Effect (ADR 0106): writes its entry in the Run's Effect
    /// journal before its body starts and answers `perform` with the entry and
    /// an `idempotency_key`, or the journal's answer, `journal` with the output
    /// an earlier attempt or start returned or `reconciled` after a person's
    /// "it happened", when the body must not run. An uncertain Effect raises
    /// `effect_uncertain`; a key declared again in one attempt while its body
    /// runs or after its answer raises `effect_key_reused`; across attempts of
    /// one namespace, the call waits until a body still running under its key
    /// is judged. Called by the SDKs' `run.effect` only.
    ///
    /// Records how an Effect's body ended (ADR 0106), judged by whether the
    /// engine sent anything for it: a body that returned a value the Effect
    /// journal keeps is `done` and never runs again; one that did not, with
    /// nothing sent or repeatable, is `dropped`, and runs at its next
    /// declaration; one that sent something and is not repeatable is
    /// `uncertain` until a person reconciles it. A returned value larger than
    /// `effect.output.max_size` with nothing sent raises
    /// `effect_output_invalid`. Called by the SDKs' `run.effect` only.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future while `body` runs sends `effect.close`
    /// with `cut_short`; the engine judges the Effect by whether anything was
    /// sent before the drop.
    pub fn effect<'a, F, Fut, T, E>(
        &self,
        key: impl Into<String>,
        body: F,
    ) -> DeclareEffect<'a, F, Fut, T, E>
    where
        F: FnOnce(Effect) -> Fut + Send + 'a,
        Fut: Future<Output = Result<T, E>> + Send + 'a,
        T: Serialize + DeserializeOwned + Send + 'static,
        E: From<Error> + Into<BoxError> + Send + 'static,
    {
        DeclareEffect {
            host: self.host.clone(),
            key: key.into(),
            body,
            repeatable: false,
            _markers: PhantomData,
        }
    }
}

/// C-SEND-SYNC: `Effect` and `EffectResult<T>` are `Send + Sync`, and the
/// future `run.effect(...)` returns is `Send` (ADR 0112).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    fn assert_future_send<F: Future + Send>(_: &F) {}
    #[expect(dead_code, reason = "compile-time Send assertion on Run::effect")]
    fn check(run: &Run) {
        let future = run
            .effect("k", async |_effect: Effect| Ok::<_, Error>("v".to_owned()))
            .into_future();
        assert_future_send(&future);
    }
    send_sync_static::<Effect>();
    send_sync_static::<EffectResult<String>>();
};

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use goodfetch_protocol::effect::EffectClosed;
    use goodfetch_protocol::error_code::ErrorCode;
    use goodfetch_protocol::run::UncertainEffect;
    use serde_json::json;

    use super::{EffectResult, OpenedAction, decode_opened, is_cut_short, settle_error};
    use crate::error::{BoxError, Error};
    use crate::testing::FakeError as _;

    #[derive(Debug, thiserror::Error)]
    enum AppError {
        #[error("sdk: {0}")]
        Sdk(#[from] Error),
        #[error("other: {0}")]
        Other(&'static str),
    }

    #[derive(Debug, thiserror::Error)]
    #[error("outer: {0}")]
    struct OuterError(#[source] AppError);

    impl From<Error> for OuterError {
        fn from(error: Error) -> Self {
            Self(AppError::from(error))
        }
    }

    fn uncertain_close() -> EffectClosed {
        EffectClosed::Uncertain {
            effect: Box::new(UncertainEffect {
                entry: "1".to_owned(),
                key: Some("charge-1".to_owned()),
                instruction: None,
                request: None,
                reason: "failed_after_send".to_owned(),
                first_command: Some("page.goto".to_owned()),
                since: SystemTime::UNIX_EPOCH,
            }),
            cause: None,
        }
    }

    #[test]
    fn decode_opened_preserves_unknown_source_from_newer_engine() {
        let raw = json!({ "answer": "external_vault", "vault": "v1" });
        let decoded = decode_opened::<String>(raw.clone()).unwrap();
        match decoded {
            OpenedAction::Done(EffectResult::Unknown { source, raw: kept }) => {
                assert_eq!(source, "external_vault");
                assert_eq!(kept, raw);
            }
            other => panic!(
                "expected Unknown, got {:?}",
                matches!(other, OpenedAction::Perform { .. })
            ),
        }
    }

    #[test]
    fn cut_short_detects_direct_boxed_and_custom_wrapped_cancellation_errors() {
        let cancelled = Error::fake(ErrorCode::CALL_CANCELLED, "cancelled");
        assert!(is_cut_short(&cancelled));

        let boxed: BoxError = Box::new(Error::fake(ErrorCode::CALL_CANCELLED, "cancelled"));
        assert!(is_cut_short(&boxed));

        let boxed_wrapped: BoxError = Box::new(OuterError(AppError::from(Error::fake(
            ErrorCode::CALL_CANCELLED,
            "cancelled",
        ))));
        assert!(is_cut_short(&boxed_wrapped));

        // Custom `thiserror` enum wrapping CALL_CANCELLED propagates cancellation
        // rather than turning into `effect_uncertain`.
        let app_cancelled = AppError::from(Error::fake(ErrorCode::CALL_CANCELLED, "cancelled"));
        let settled =
            settle_error::<(), _>(app_cancelled, false, Ok(uncertain_close())).unwrap_err();
        match settled {
            AppError::Sdk(err) => assert_eq!(err.code(), ErrorCode::CALL_CANCELLED),
            other @ AppError::Other(_) => {
                panic!("expected AppError::Sdk(CALL_CANCELLED), got {other:?}")
            }
        }

        // Nested custom error wrapping `attempt_ended` also propagates cancellation.
        let nested_ended = OuterError(AppError::from(Error::fake(
            ErrorCode::new("attempt_ended").unwrap(),
            "attempt ended",
        )));
        let settled_nested =
            settle_error::<(), _>(nested_ended, false, Ok(uncertain_close())).unwrap_err();
        match settled_nested.0 {
            AppError::Sdk(err) => assert_eq!(err.code().as_str(), "attempt_ended"),
            other @ AppError::Other(_) => {
                panic!("expected OuterError(Sdk(attempt_ended)), got {other:?}")
            }
        }

        // Non-cancellation custom error turns into `effect_uncertain` after send.
        let settled_other =
            settle_error::<(), _>(AppError::Other("business"), false, Ok(uncertain_close()))
                .unwrap_err();
        match settled_other {
            AppError::Sdk(err) => assert_eq!(err.code(), ErrorCode::EFFECT_UNCERTAIN),
            other @ AppError::Other(_) => {
                panic!("expected AppError::Sdk(EFFECT_UNCERTAIN), got {other:?}")
            }
        }

        // Non-cancellation custom error with `Dropped` returns original variant unchanged.
        let settled_dropped = settle_error::<(), _>(
            AppError::Other("business"),
            false,
            Ok(EffectClosed::Dropped { sent: false }),
        )
        .unwrap_err();
        assert!(matches!(settled_dropped, AppError::Other("business")));
    }
}
