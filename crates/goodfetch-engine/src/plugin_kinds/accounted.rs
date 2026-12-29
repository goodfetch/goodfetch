//! Shared accounted Plugin call execution (ADRs 0033 and 0129): charges
//! `plugin_calls` before sending, measures elapsed monotonic duration on the
//! engine [`Clock`], extracts the failure Error code, records the Run trace
//! line and charges `plugin_time` on completion, and merges post-call Usage
//! refusals across all six Plugin kinds.

use std::future::Future;

use super::{Accounts, PluginCall};
use crate::call_error::CallError;
use crate::clock::Clock;

/// When Usage accounting refused an accounted Plugin call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalPhase {
    /// Refused before sending (`plugin_calls` Limit exceeded).
    BeforeCall,
    /// Refused after a successful call ended (`plugin_time` Limit exceeded).
    AfterCall,
}

/// Runs one accounted Plugin call against `accounts` and `clock`:
///
/// 1. Charges `plugin_calls` via [`Accounts::call_starts`] before polling
///    `invoke`; a refusal short-circuits through `on_refused(BeforeCall, err)`.
/// 2. Records the monotonic start instant on `clock` and awaits `invoke`.
/// 3. Extracts the failure Error code via `error_code`, finishes `call` with
///    the elapsed duration, and charges `plugin_time` + writes the Run trace
///    line via [`Accounts::call_ended`].
/// 4. If `invoke` succeeded and `call_ended` refused, returns
///    `Err(on_refused(AfterCall, err))`; if `invoke` failed, preserves the
///    invocation's own error.
///
/// # Errors
///
/// Returns `invoke`'s error or the mapped Usage refusal error from
/// `on_refused`.
///
/// # Cancel safety
///
/// Dropping the future after `call_starts` succeeds abandons `invoke` without
/// calling `call_ended`: the call remains charged in `plugin_calls` with no
/// `plugin_time` charge or Run trace line.
pub async fn run<T, E, F>(
    call: PluginCall<'_>,
    accounts: &dyn Accounts,
    clock: &Clock,
    invoke: F,
    error_code: impl FnOnce(&E) -> Option<&'static str>,
    on_refused: impl FnOnce(RefusalPhase, CallError) -> E,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    if let Err(refused) = accounts.call_starts(&call).await {
        return Err(on_refused(RefusalPhase::BeforeCall, refused));
    }
    let started = clock.now();
    let outcome = invoke.await;
    let failed = outcome.as_ref().err().and_then(error_code);
    let ended = call.ended(clock.now().duration_since(started), failed);
    match (outcome, accounts.call_ended(&ended).await) {
        (Ok(_), Err(refused)) => Err(on_refused(RefusalPhase::AfterCall, refused)),
        (outcome, _) => outcome,
    }
}

/// Runs an accounted Plugin call when `accounts` is `Some`, or awaits `invoke`
/// directly with zero accounting overhead when `accounts` is `None`.
///
/// # Errors
///
/// Same as [`run`].
///
/// # Cancel safety
///
/// Same as [`run`] when `accounts` is `Some`; dropping when `accounts` is
/// `None` simply drops `invoke`.
pub async fn run_optional<T, E, F>(
    call: PluginCall<'_>,
    accounts: Option<&dyn Accounts>,
    clock: &Clock,
    invoke: F,
    error_code: impl FnOnce(&E) -> Option<&'static str>,
    on_refused: impl FnOnce(RefusalPhase, CallError) -> E,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let Some(accounts) = accounts else {
        return invoke.await;
    };
    run(call, accounts, clock, invoke, error_code, on_refused).await
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests drive accounted Plugin calls on a paused Clock (ADR 0059)"
)]
#[expect(
    clippy::disallowed_types,
    reason = "unit test recorder uses std::sync::Mutex only for synchronous pushes, never across an `.await`, outside loom (ADR 0060)"
)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    use futures_util::future::BoxFuture;
    use goodfetch_protocol::usage::LIMIT_REACHED;

    use super::{RefusalPhase, run, run_optional};
    use crate::call_error::CallError;
    use crate::clock::Clock;
    use crate::plugin_kinds::{Accounts, PluginCall, Primitive};

    #[derive(Debug, Default)]
    struct StubAccounts {
        refuse_start: bool,
        refuse_end: bool,
        events: Mutex<Vec<(&'static str, u64, Option<&'static str>)>>,
    }

    impl Accounts for StubAccounts {
        fn call_starts<'call>(
            &'call self,
            call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            self.events
                .lock()
                .unwrap()
                .push(("starts", call.time, call.failed));
            let refuse = self.refuse_start;
            Box::pin(async move {
                if refuse {
                    Err(CallError::new(&LIMIT_REACHED, "plugin_calls limit", &()))
                } else {
                    Ok(())
                }
            })
        }

        fn call_ended<'call>(
            &'call self,
            call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            self.events
                .lock()
                .unwrap()
                .push(("ended", call.time, call.failed));
            let refuse = self.refuse_end;
            Box::pin(async move {
                if refuse {
                    Err(CallError::new(&LIMIT_REACHED, "plugin_time limit", &()))
                } else {
                    Ok(())
                }
            })
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum TestErr {
        Failed(&'static str),
        Refused(RefusalPhase, &'static str),
    }

    #[test]
    fn success_accounts_elapsed_duration_and_trace_line() {
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
            let accounts = StubAccounts::default();
            let call = PluginCall::of("acme-ext", Primitive::ExtractContent);

            let out: Result<&str, TestErr> = run(
                call,
                &accounts,
                &clock,
                async {
                    tokio::time::advance(Duration::from_micros(12_300)).await;
                    Ok("ok")
                },
                |_| None,
                |phase, err| TestErr::Refused(phase, err.code()),
            )
            .await;

            assert_eq!(out, Ok("ok"));
            assert_eq!(
                *accounts.events.lock().unwrap(),
                vec![("starts", 0, None), ("ended", 13, None)]
            );
        });
    }

    #[test]
    fn pre_call_refusal_short_circuits_without_invoking_or_calling_ended() {
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH);
            let accounts = StubAccounts {
                refuse_start: true,
                ..StubAccounts::default()
            };
            let invoked = AtomicBool::new(false);
            let call = PluginCall::of("acme-hook", Primitive::HookCall);

            let out: Result<(), TestErr> = run(
                call,
                &accounts,
                &clock,
                async {
                    invoked.store(true, Ordering::SeqCst);
                    Ok(())
                },
                |_| None,
                |phase, err| TestErr::Refused(phase, err.code()),
            )
            .await;

            assert_eq!(
                out,
                Err(TestErr::Refused(
                    RefusalPhase::BeforeCall,
                    LIMIT_REACHED.name
                ))
            );
            assert!(!invoked.load(Ordering::SeqCst));
            assert_eq!(*accounts.events.lock().unwrap(), vec![("starts", 0, None)]);
        });
    }

    #[test]
    fn post_call_refusal_overrides_ok_but_preserves_invocation_error() {
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH);
            let accounts = StubAccounts {
                refuse_end: true,
                ..StubAccounts::default()
            };

            let ok_refused: Result<(), TestErr> = run(
                PluginCall::of("acme-notify", Primitive::NotificationSend),
                &accounts,
                &clock,
                async {
                    tokio::time::advance(Duration::from_millis(5)).await;
                    Ok(())
                },
                |_| None,
                |phase, err| TestErr::Refused(phase, err.code()),
            )
            .await;
            assert_eq!(
                ok_refused,
                Err(TestErr::Refused(
                    RefusalPhase::AfterCall,
                    LIMIT_REACHED.name
                ))
            );

            let err_kept: Result<(), TestErr> = run(
                PluginCall::of("acme-secret", Primitive::SecretResolve),
                &accounts,
                &clock,
                async { Err(TestErr::Failed("secret_unavailable")) },
                |err| match err {
                    TestErr::Failed(code) => Some(*code),
                    TestErr::Refused(_, code) => Some(*code),
                },
                |phase, err| TestErr::Refused(phase, err.code()),
            )
            .await;
            assert_eq!(err_kept, Err(TestErr::Failed("secret_unavailable")));
            assert_eq!(
                *accounts.events.lock().unwrap(),
                vec![
                    ("starts", 0, None),
                    ("ended", 5, None),
                    ("starts", 0, None),
                    ("ended", 0, Some("secret_unavailable")),
                ]
            );
        });
    }

    #[test]
    fn run_optional_skips_accounting_when_none() {
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH);
            let call = PluginCall::of("acme-sink", Primitive::ExtractContent);

            let out: Result<u32, TestErr> = run_optional(
                call,
                None,
                &clock,
                async { Ok(42) },
                |_| None,
                |phase, err| TestErr::Refused(phase, err.code()),
            )
            .await;
            assert_eq!(out, Ok(42));
        });
    }
}
