//! The public Challenge solver Plugin kind seam (ADRs 0033, 0104, 0127, 0129
//! and 0150; ticket #4400): its single primitive, `challenge.solve`, and the
//! concrete driver above confined process Plugins and registered SDK handlers.
//!
//! Contains no solving logic, scripted interactive steps, or built-in
//! third-party solver adapters (ADR 0150). The driver accounts for each call
//! through [`Accounts`], enforces the bounded step deadline, decodes
//! [`ChallengeSolveResult`] (refusing contradictory `solved && needs_human`
//! payloads as `challenge_handler_failed`), and leaves Page-check clearance
//! and `needs_human` page-identity verification to the Challenge ladder.

use futures_util::future::BoxFuture;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::plugin::kinds::{
    CHALLENGE_HANDLER_FAILED, CHALLENGE_SOLVE, CHALLENGE_SOLVER, CHALLENGE_SOLVER_UNAVAILABLE,
    ChallengeHandlerFailedDetails, ChallengeSolveParams, ChallengeSolveResult,
    ChallengeSolverUnavailableDetails,
};
use goodfetch_protocol::run::PluginConfinement;

use super::run_plugins::RunKindPlugin;
use super::{Accounts, Failure, PluginCall, Primitive, call_sdk_handler};
use crate::call_error::{CallError, named};
use crate::client::Client;
use crate::clock::Clock;
use crate::deadline::Deadline;
use crate::plugin_host::instance::{CallFailure, CallOptions, PluginInstance};
use crate::wire::Received;

/// Narrow primitive trait filled by each Challenge solver transport (process
/// Plugin or SDK handler; ADR 0129).
pub trait ChallengeSolverPrimitives: Send + Sync {
    /// Its Plugin or SDK handler name, as `challenge.solver` names it.
    fn name(&self) -> &str;

    /// Dispatches `challenge.solve` with `params`.
    fn solve<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>>;

    /// Dispatches `challenge.solve` under `deadline` when the transport handles
    /// cancellation (`$/cancel`) directly.
    fn solve_under<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        let _ = (params, deadline);
        None
    }
}

/// A Challenge solver served by a confined process Plugin instance.
#[derive(Clone, Debug)]
pub struct ProcessChallengeSolver {
    name: String,
    instance: PluginInstance,
    confinement: PluginConfinement,
}

impl ProcessChallengeSolver {
    /// Wraps `instance` serving the Challenge solver Plugin `name`.
    #[must_use]
    pub fn new(name: String, instance: PluginInstance) -> Self {
        Self {
            name,
            instance,
            confinement: PluginConfinement::Full,
        }
    }

    /// Records how `instance` was confined (`full` or `reduced`).
    #[must_use]
    pub const fn with_confinement(mut self, confinement: PluginConfinement) -> Self {
        self.confinement = confinement;
        self
    }

    /// Confinement level of this process Plugin instance.
    #[must_use]
    pub const fn confinement(&self) -> PluginConfinement {
        self.confinement
    }
}

impl ChallengeSolverPrimitives for ProcessChallengeSolver {
    fn name(&self) -> &str {
        &self.name
    }

    fn solve<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.instance.call(CHALLENGE_SOLVE, params))
    }

    fn solve_under<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        Some(Box::pin(self.instance.call_under(
            CHALLENGE_SOLVE,
            params,
            CallOptions::read(deadline.clone()),
        )))
    }
}

/// A Challenge solver served by an SDK handler registered on `connect()`
/// (ADR 0104).
#[derive(Clone, Debug)]
pub struct SdkChallengeSolver {
    name: String,
    client: Client,
    clock: Clock,
}

impl SdkChallengeSolver {
    /// Wraps `client` serving the registered Challenge solver handler `name`.
    #[must_use]
    pub fn new(name: String, client: Client, clock: Clock) -> Self {
        Self {
            name,
            client,
            clock,
        }
    }

    /// The owning Connection's [`Client`] handle that serves this SDK handler.
    #[must_use]
    pub const fn client(&self) -> &Client {
        &self.client
    }

    async fn dispatch(
        &self,
        params: &ChallengeSolveParams,
        deadline: Option<&Deadline>,
    ) -> Result<Received, CallFailure> {
        let wire_params = ChallengeSolveParams {
            url: params.url.clone(),
            kind: params.kind.clone(),
            session_id: params.session_id.clone(),
            page_id: params.page_id.clone(),
            handler: Some(self.name.clone()),
        };
        call_sdk_handler(
            &self.client,
            &self.clock,
            CHALLENGE_SOLVE,
            &wire_params,
            (deadline.map(|d| (d, WaitedFor::PLUGIN_ANSWER)), None),
            || unavailable(&self.name),
            (CHALLENGE_HANDLER_FAILED.name, &[("handler", &self.name)]),
        )
        .await
    }
}

impl ChallengeSolverPrimitives for SdkChallengeSolver {
    fn name(&self) -> &str {
        &self.name
    }

    fn solve<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.dispatch(params, None))
    }

    fn solve_under<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        Some(Box::pin(self.dispatch(params, Some(deadline))))
    }
}

/// A Challenge solver resolved for a Run: either a confined process Plugin or
/// an unconfined SDK handler on the Run's owning Connection.
#[derive(Clone, Debug)]
pub enum RunChallengeSolver {
    /// A confined process Plugin instance.
    Process(ProcessChallengeSolver),
    /// An unconfined SDK handler registered on `connect()`.
    Sdk(SdkChallengeSolver),
}

impl RunChallengeSolver {
    /// Wraps what [`super::run_plugins::RunPlugins::plugin_of_kind_for_run`]
    /// resolved for `name`.
    #[must_use]
    pub fn from_resolved(name: String, resolved: RunKindPlugin) -> Self {
        match resolved {
            RunKindPlugin::Process {
                instance,
                confinement,
            } => Self::Process(
                ProcessChallengeSolver::new(name, instance).with_confinement(confinement),
            ),
            RunKindPlugin::Sdk { client, clock } => {
                Self::Sdk(SdkChallengeSolver::new(name, client, clock))
            }
        }
    }

    /// Whether this solver runs as an unconfined SDK handler.
    #[must_use]
    pub const fn is_sdk_handler(&self) -> bool {
        matches!(self, Self::Sdk(_))
    }

    /// The owning Connection's [`Client`] when this solver is an SDK handler.
    #[must_use]
    pub const fn sdk_client(&self) -> Option<&Client> {
        match self {
            Self::Process(_) => None,
            Self::Sdk(solver) => Some(solver.client()),
        }
    }

    /// Confinement level (`full`, `reduced`, or `unconfined`).
    #[must_use]
    pub const fn confinement(&self) -> PluginConfinement {
        match self {
            Self::Process(solver) => solver.confinement(),
            Self::Sdk(_) => PluginConfinement::Unconfined,
        }
    }
}

impl ChallengeSolverPrimitives for RunChallengeSolver {
    fn name(&self) -> &str {
        match self {
            Self::Process(solver) => solver.name(),
            Self::Sdk(solver) => solver.name(),
        }
    }

    fn solve<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        match self {
            Self::Process(solver) => solver.solve(params),
            Self::Sdk(solver) => solver.solve(params),
        }
    }

    fn solve_under<'call>(
        &'call self,
        params: &'call ChallengeSolveParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        match self {
            Self::Process(solver) => solver.solve_under(params, deadline),
            Self::Sdk(solver) => solver.solve_under(params, deadline),
        }
    }
}

/// Concrete driver for the `challenge` Plugin kind (ADRs 0033, 0104 and 0129).
pub struct ChallengeSolverDriver<'a> {
    implementation: &'a dyn ChallengeSolverPrimitives,
    accounts: &'a dyn Accounts,
    clock: &'a Clock,
    deadline: &'a Deadline,
}

impl<'a> ChallengeSolverDriver<'a> {
    /// Builds a driver calling `implementation`, accounting to `accounts`, and
    /// bounded by `deadline` on `clock`.
    #[must_use]
    pub fn new(
        implementation: &'a dyn ChallengeSolverPrimitives,
        accounts: &'a dyn Accounts,
        clock: &'a Clock,
        deadline: &'a Deadline,
    ) -> Self {
        Self {
            implementation,
            accounts,
            clock,
            deadline,
        }
    }

    /// Invokes `challenge.solve` with `params`, charging `plugin_calls` before
    /// sending and recording `plugin_time` and outcome in the Run trace once
    /// finished.
    ///
    /// # Errors
    ///
    /// - [`Failure::Refused`] if Usage Limits refuse the call or its time;
    /// - [`Failure::DeadlineExceeded`] if `deadline` elapses first;
    /// - [`Failure::Answered`] for catalog Error codes answered by the solver;
    /// - [`Failure::Malformed`] (`challenge_handler_failed`) for invalid JSON,
    ///   unknown error codes, or contradictory `solved && needs_human` results;
    /// - [`Failure::Crashed`], [`Failure::Quarantined`], or [`Failure::Ended`]
    ///   if the Plugin crashes or disconnects.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the in-flight call; a call dropped after
    /// `call_starts` stays charged with no recorded duration or trace line.
    pub async fn solve(
        &self,
        params: ChallengeSolveParams,
    ) -> Result<ChallengeSolveResult, Failure> {
        let call = PluginCall::of(self.implementation.name(), Primitive::ChallengeSolve);
        self.accounts
            .call_starts(&call)
            .await
            .map_err(Failure::Refused)?;
        let started = self.clock.now();
        let outcome = self.invoke(&params).await;
        let failed = outcome.as_ref().err().map(|failure| failure.error().code());
        let ended = call.ended(self.clock.now().duration_since(started), failed);
        match (outcome, self.accounts.call_ended(&ended).await) {
            (Ok(_), Err(refused)) => Err(Failure::Refused(refused)),
            (outcome, _) => outcome,
        }
    }

    async fn invoke(&self, params: &ChallengeSolveParams) -> Result<ChallengeSolveResult, Failure> {
        let handler_failed = || self.handler_failed();
        let received = if let Some(under) = self.implementation.solve_under(params, self.deadline) {
            under
                .await
                .map_err(|failure| Failure::of(failure, handler_failed))?
        } else {
            self.deadline
                .within(
                    self.clock,
                    WaitedFor::PLUGIN_ANSWER,
                    self.implementation.solve(params),
                )
                .await
                .map_err(Failure::DeadlineExceeded)?
                .map_err(|failure| Failure::of(failure, handler_failed))?
        };
        let result = received.read::<ChallengeSolveResult>().map_err(|error| {
            tracing::warn!(
                solver = self.implementation.name(),
                %error,
                "a Challenge solver's answer did not match `ChallengeSolveResult`"
            );
            Failure::Malformed(handler_failed())
        })?;
        if result.solved && result.needs_human {
            tracing::warn!(
                solver = self.implementation.name(),
                "a Challenge solver answered both `solved: true` and `needs_human: true`"
            );
            return Err(Failure::Malformed(handler_failed()));
        }
        Ok(result)
    }

    fn handler_failed(&self) -> CallError {
        let solver = self.implementation.name();
        CallError::new(
            &CHALLENGE_HANDLER_FAILED,
            format!(
                "The Challenge solver `{solver}` that {} names answered an invalid shape; details are in the log at `warn`.",
                named::setting(CHALLENGE_SOLVER.name),
            ),
            &ChallengeHandlerFailedDetails {
                handler: solver.to_owned(),
                exception_type: None,
                exception_message: None,
                exception_stack: None,
            },
        )
    }
}

/// Builds `challenge_solver_unavailable` for `solver` (ADR 0104).
#[must_use]
pub fn unavailable(solver: &str) -> CallError {
    CallError::new(
        &CHALLENGE_SOLVER_UNAVAILABLE,
        format!(
            "No one answers for the Challenge solver `{solver}` that {} names: no installed Challenge solver Plugin or registered SDK handler answered; why is in the log at `warn`.",
            named::setting(CHALLENGE_SOLVER.name),
        ),
        &ChallengeSolverUnavailableDetails {
            solver: solver.to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::settings::TIMEOUT_PLUGIN;
    use goodfetch_protocol::usage::LIMIT_REACHED;
    use serde_json::json;

    use super::*;
    use crate::sync::Mutex;

    struct RecordingAccounts {
        starts: Mutex<Vec<String>>,
        ends: Mutex<Vec<(String, Option<&'static str>)>>,
        refuse_start: bool,
    }

    impl RecordingAccounts {
        fn allowing() -> Self {
            Self {
                starts: Mutex::new(Vec::new()),
                ends: Mutex::new(Vec::new()),
                refuse_start: false,
            }
        }

        fn refusing() -> Self {
            Self {
                starts: Mutex::new(Vec::new()),
                ends: Mutex::new(Vec::new()),
                refuse_start: true,
            }
        }
    }

    impl Accounts for RecordingAccounts {
        fn call_starts<'call>(
            &'call self,
            call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            let refuse = self.refuse_start;
            self.starts
                .lock()
                .push(format!("{}:{}:{}", call.plugin, call.kind, call.method));
            Box::pin(async move {
                if refuse {
                    Err(CallError::new(&LIMIT_REACHED, "limit reached", &json!({})))
                } else {
                    Ok(())
                }
            })
        }

        fn call_ended<'call>(
            &'call self,
            call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            self.ends.lock().push((call.plugin.to_owned(), call.failed));
            Box::pin(async { Ok(()) })
        }
    }

    struct StubSolver {
        answer: Arc<Mutex<Option<Result<String, CallFailure>>>>,
        delay: Option<Duration>,
        clock: Clock,
        called: Arc<Mutex<usize>>,
    }

    impl ChallengeSolverPrimitives for StubSolver {
        fn name(&self) -> &'static str {
            "stub_solver"
        }

        fn solve<'call>(
            &'call self,
            _params: &'call ChallengeSolveParams,
        ) -> BoxFuture<'call, Result<Received, CallFailure>> {
            let answer = Arc::clone(&self.answer);
            let called = Arc::clone(&self.called);
            let delay = self.delay;
            let clock = self.clock;
            Box::pin(async move {
                *called.lock() += 1;
                if let Some(delay) = delay {
                    clock.sleep(delay).await;
                }
                match answer.lock().take().expect("answer armed") {
                    Ok(body) => Ok(Received::of_json(body)),
                    Err(err) => Err(err),
                }
            })
        }
    }

    fn sample_params() -> ChallengeSolveParams {
        ChallengeSolveParams {
            url: "https://example.test/challenge".to_owned(),
            kind: "challenge".to_owned(),
            session_id: Some("sess-1".to_owned()),
            page_id: Some("page-1".to_owned()),
            handler: None,
        }
    }

    fn paused_clock() -> Clock {
        #[expect(
            clippy::disallowed_methods,
            reason = "deterministic driver unit test on Clock::paused() (ADRs 0059 and 0062)"
        )]
        Clock::paused(std::time::SystemTime::UNIX_EPOCH)
    }

    #[test]
    fn driver_decodes_needs_human_and_solved_outcomes_and_records_accounting() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let clock = paused_clock();
            let accounts = RecordingAccounts::allowing();
            let deadline = Deadline::of_resolved(None, &TIMEOUT_PLUGIN);

            let solver = StubSolver {
                answer: Arc::new(Mutex::new(Some(Ok(
                    json!({ "needs_human": true, "reason": "interactive_check" }).to_string(),
                )))),
                delay: None,
                clock,
                called: Arc::new(Mutex::new(0)),
            };
            let driver = ChallengeSolverDriver::new(&solver, &accounts, &clock, &deadline);
            let res = driver.solve(sample_params()).await.unwrap();
            assert!(!res.solved);
            assert!(res.needs_human);
            assert_eq!(res.reason.as_deref(), Some("interactive_check"));
            assert_eq!(
                accounts.starts.lock().as_slice(),
                &["stub_solver:challenge:challenge.solve"]
            );
            assert_eq!(
                accounts.ends.lock().as_slice(),
                &[("stub_solver".to_owned(), None)]
            );
        });
    }

    #[test]
    fn driver_rejects_contradictory_solved_and_needs_human_and_unknown_fields() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            async fn assert_malformed(
                clock: Clock,
                deadline: &Deadline,
                payload: serde_json::Value,
            ) {
                let accounts = RecordingAccounts::allowing();
                let solver = StubSolver {
                    answer: Arc::new(Mutex::new(Some(Ok(payload.to_string())))),
                    delay: None,
                    clock,
                    called: Arc::new(Mutex::new(0)),
                };
                let driver = ChallengeSolverDriver::new(&solver, &accounts, &clock, deadline);
                let err = driver.solve(sample_params()).await.unwrap_err();
                assert!(
                    matches!(err, Failure::Malformed(_)),
                    "expected Malformed for {payload}, got {err:?}"
                );
                assert_eq!(err.error().code(), CHALLENGE_HANDLER_FAILED.name);
                assert_eq!(
                    accounts.ends.lock().as_slice(),
                    &[(
                        "stub_solver".to_owned(),
                        Some(CHALLENGE_HANDLER_FAILED.name)
                    )]
                );
            }
            let clock = paused_clock();
            let deadline = Deadline::of_resolved(None, &TIMEOUT_PLUGIN);
            assert_malformed(
                clock,
                &deadline,
                json!({ "solved": true, "needs_human": true }),
            )
            .await;
            assert_malformed(
                clock,
                &deadline,
                json!({ "solved": false, "extra_field": 1 }),
            )
            .await;
        });
    }

    #[test]
    fn driver_respects_accounts_refusal_and_deadline() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let clock = paused_clock();
            let deadline = Deadline::given(
                &TIMEOUT_PLUGIN,
                50,
                goodfetch_protocol::settings::SettingsLayer::Default,
            );

            // Refusal before call leaves the solver uninvoked.
            let called = Arc::new(Mutex::new(0));
            let solver = StubSolver {
                answer: Arc::new(Mutex::new(Some(Ok(json!({ "solved": true }).to_string())))),
                delay: None,
                clock,
                called: Arc::clone(&called),
            };
            let refusing = RecordingAccounts::refusing();
            let err = ChallengeSolverDriver::new(&solver, &refusing, &clock, &deadline)
                .solve(sample_params())
                .await
                .unwrap_err();
            assert!(matches!(err, Failure::Refused(_)));
            assert_eq!(*called.lock(), 0);

            // Exceeding deadline cancels with Failure::DeadlineExceeded.
            let slow = StubSolver {
                answer: Arc::new(Mutex::new(Some(Ok(json!({ "solved": true }).to_string())))),
                delay: Some(Duration::from_secs(5)),
                clock,
                called: Arc::new(Mutex::new(0)),
            };
            let allowing = RecordingAccounts::allowing();
            let err = ChallengeSolverDriver::new(&slow, &allowing, &clock, &deadline)
                .solve(sample_params())
                .await
                .unwrap_err();
            assert!(matches!(err, Failure::DeadlineExceeded(_)));
        });
    }
}
