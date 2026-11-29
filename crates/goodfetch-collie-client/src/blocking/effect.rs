//! Blocking declared Effects (`blocking::Run::effect`, ADRs 0081 and 0106).

use std::marker::PhantomData;

use goodfetch_protocol::effect::{
    EFFECT_CLOSE, EFFECT_OPEN, EffectCloseParams, EffectClosed, EffectOpenParams, EffectOutcome,
};
use goodfetch_protocol::run::RunId;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::effect::{
    CutShortGuard, Effect, EffectResult, OpenedAction, close_outcome_for_error, decode_opened,
    finish_returned, is_cut_short, settle_error, settle_non_json,
};
use crate::error::{BoxError, Error};

/// A declared Effect on a blocking [`super::Run`], which [`Self::send`] runs.
#[must_use = "an Effect is declared only when send() is called"]
pub struct DeclareEffect<'a, F, T, E> {
    run: &'a crate::Run,
    key: String,
    body: F,
    repeatable: bool,
    _markers: PhantomData<fn() -> (T, E)>,
}

impl<'a, F, T, E> DeclareEffect<'a, F, T, E> {
    pub(crate) fn new(run: &'a crate::Run, key: String, body: F) -> Self {
        Self {
            run,
            key,
            body,
            repeatable: false,
            _markers: PhantomData,
        }
    }

    /// Declares the body safe to run again (ADR 0106): a body that sent
    /// something and did not return then propagates its original error and
    /// runs again at its next declaration instead of leaving the Effect
    /// uncertain.
    pub fn repeatable(mut self) -> Self {
        self.repeatable = true;
        self
    }
}

impl<F, T, E> DeclareEffect<'_, F, T, E>
where
    F: FnOnce(Effect) -> Result<T, E>,
    T: Serialize + DeserializeOwned + Send + 'static,
    E: From<Error> + Into<BoxError> + 'static,
{
    /// Declares the Effect and blocks the calling thread until it settles.
    ///
    /// # Errors
    ///
    /// Returns the body's own error `E` unchanged when nothing was sent, when
    /// `repeatable` was set, or when the body was cut short; returns
    /// `effect_uncertain` (converted to `E`) when the body failed after a send
    /// and is not repeatable; or any SDK/engine error (`effect_key_invalid`,
    /// `effect_key_reused`, `effect_output_invalid`, `closed`).
    pub fn send(self) -> Result<EffectResult<T>, E> {
        let run_id = self.run.host.id().clone();
        let opened = open_blocking(self.run, run_id.clone(), self.key.clone(), self.repeatable)
            .map_err(E::from)?;
        let (entry, idempotency_key) = match decode_opened(opened).map_err(E::from)? {
            OpenedAction::Perform {
                entry,
                idempotency_key,
            } => (entry, idempotency_key),
            OpenedAction::Done(result) => return Ok(result),
        };
        let mut guard = CutShortGuard::armed(self.run.host.clone(), run_id.clone(), entry.clone());
        let body_result = (self.body)(Effect::new(self.key.clone(), idempotency_key));
        guard.disarm();
        settle_blocking(self.run, run_id, &self.key, entry, body_result)
    }
}

fn open_blocking(
    run: &crate::Run,
    run_id: RunId,
    key: String,
    repeatable: bool,
) -> Result<Value, Error> {
    let call_host = run.host.clone();
    run.host.wait(async move {
        crate::markers::warn_operation(EFFECT_OPEN.name);
        crate::markers::warn_operation(EFFECT_CLOSE.name);
        call_host
            .call(
                EFFECT_OPEN.name,
                EffectOpenParams {
                    run_id,
                    key,
                    repeatable,
                    attempt: None,
                },
            )
            .await
    })
}

fn close_blocking(
    run: &crate::Run,
    run_id: RunId,
    entry: String,
    outcome: EffectOutcome,
) -> Result<EffectClosed, Error> {
    let call_host = run.host.clone();
    run.host.wait(async move {
        call_host
            .call(
                EFFECT_CLOSE.name,
                EffectCloseParams {
                    run_id,
                    entry,
                    outcome,
                },
            )
            .await
    })
}

fn settle_blocking<T, E>(
    run: &crate::Run,
    run_id: RunId,
    key: &str,
    entry: String,
    body_result: Result<T, E>,
) -> Result<EffectResult<T>, E>
where
    T: Serialize,
    E: From<Error> + Into<BoxError> + 'static,
{
    match body_result {
        Ok(value) => match serde_json::to_value(&value) {
            Ok(json_output) => {
                let closed = close_blocking(
                    run,
                    run_id,
                    entry,
                    EffectOutcome::Returned {
                        output: Some(json_output),
                    },
                )
                .map_err(E::from)?;
                finish_returned(key, value, closed).map_err(E::from)
            }
            Err(serde_error) => {
                let output_error =
                    Error::effect_output_invalid(key, &serde_error.to_string(), None);
                let closed =
                    close_blocking(run, run_id, entry, EffectOutcome::Threw).map_err(E::from)?;
                settle_non_json(output_error, closed)
            }
        },
        Err(error) => {
            let cut_short = is_cut_short(&error);
            let close_result =
                close_blocking(run, run_id, entry, close_outcome_for_error(cut_short));
            settle_error(error, cut_short, close_result)
        }
    }
}
