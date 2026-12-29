//! The Plugin kinds' one call path (ADRs 0033, 0104, 0127 and 0129): each
//! kind has a narrow primitive layer (either a shared trait when multiple
//! forms exist — built-in, process Plugin through
//! [`plugin_host`](crate::plugin_host), or SDK handler — or a concrete
//! process-Plugin primitive when only one form exists) and a driver above it
//! that does what they all share. The driver validates
//! the input, waits for the answer under the call's deadline, checks the
//! answer's shape and reads its failure into one typed [`Failure`]; an
//! implementation answers for its narrow primitive alone.
//!
//! The engine classes every call itself, from the kind's method and what
//! it carries, never from the implementation's word: [`Primitive`] is the
//! table of each primitive's class.
//!
//! A failure an implementation answered is checked like any decoded input
//! (ADR 0127): a code the catalog knows is kept with its message and
//! details; an unknown code, or an answer that cannot be read or whose
//! shape the driver refuses, becomes the kind's `<kind>_handler_failed`.
//! Its text is logged at `warn` and kept out of the error.
//!
//! The driver accounts for every call it makes, whatever its form and
//! however it ends (ADR 0033), through the [`Accounts`] of the Run it is
//! for: one `plugin_calls` charged before the call goes, its `plugin_time`
//! once it ended, both counted under the implementation's name, and one
//! line of the Run trace by implementation and method with the class the
//! engine gave the call ([`PluginCall`]).
//!
//! [`extractor`] holds the Extractor's primitives and driver, and
//! [`run_plugins`] the process Plugins one Run starts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use goodfetch_protocol::catalog::{OperationClass, PluginKind, Setting};
use goodfetch_protocol::entries;
use goodfetch_protocol::plugin::extractor::{EXTRACT_CONTENT, EXTRACTOR};
use goodfetch_protocol::plugin::hook::{HOOK, HOOK_CALL};
use goodfetch_protocol::plugin::notification::{NOTIFICATION_CHANNEL, NOTIFICATION_SEND};
use goodfetch_protocol::plugin::secret::{SECRET_PROVIDER, SECRET_RESOLVE};
use goodfetch_protocol::plugin::{PLUGIN_CRASHED, PLUGIN_QUARANTINED, PluginKindName};
use goodfetch_protocol::settings::{TIMEOUT_HOOK, TIMEOUT_MODEL, TIMEOUT_PLUGIN};
use serde::Serialize;

use crate::call_error::CallError;
use crate::client::{Client, ClientRawError};
use crate::clock::Clock;
use crate::deadline::{Deadline, Enclosing};
use crate::plugin_host::instance::CallFailure;
use crate::settings::Resolved;
use crate::wire::Received;
use goodfetch_protocol::connection::{CancelledBy, WaitedFor, cancelled_call};
use tokio_util::sync::CancellationToken;

/// The SDK handlers declared by one Connection's `hello` together with the
/// [`Client`] handle used to route calls back to that Connection (ADR 0104).
/// Bound to Runs started by that Connection only so another Client's Runs
/// never route to them.
#[derive(Clone, Debug)]
pub struct SdkHandlers {
    client: Client,
    declared: Arc<BTreeMap<String, BTreeSet<String>>>,
}

impl SdkHandlers {
    /// Binds `client` to its `hello`-declared `declared` handler map.
    #[must_use]
    pub fn new(client: Client, declared: BTreeMap<String, BTreeSet<String>>) -> Self {
        Self {
            client,
            declared: Arc::new(declared),
        }
    }

    /// Whether this Connection registered a handler named `name` for `kind`.
    #[must_use]
    pub fn has(&self, kind: &str, name: &str) -> bool {
        self.declared
            .get(kind)
            .is_some_and(|names| names.contains(name))
    }

    /// The owning Connection's [`Client`].
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The declared handler names by kind.
    #[must_use]
    pub fn declared(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.declared
    }
}

pub use crate::plugin_gate::{
    EffectsGate, PluginEffectEntry, PluginEffectJournal, StreamAccountant, StreamRecord,
    StreamTransport,
};
pub use crate::plugin_host::spend::{
    DeclaredUnit, ReportedSpend, SpendAccountant, SpendTicket, limit_not_understood, limit_reached,
    plugin_price_unknown,
};

pub mod accounted;
pub mod content_type_extractor;
pub mod extractor;
pub mod hook;
pub mod notification;
pub(crate) mod prepare;
pub mod run_plugins;
pub mod secret;

/// Deadline, enclosing lease, and caller cancellation bounds for an SDK
/// handler call.
#[derive(Clone, Default)]
pub struct SdkCallBounds<'a> {
    /// The call's own deadline and what it is waiting for.
    pub deadline: Option<(&'a Deadline, WaitedFor)>,
    /// The enclosing lease bound, if any.
    pub enclosing: Option<&'a Enclosing>,
    /// Optional caller cancellation token: cancelling sends `$/cancel` and
    /// returns `call_cancelled`.
    pub cancel: Option<&'a CancellationToken>,
}

/// Error code and backfill details applied when an SDK handler answers with
/// its kind's `<kind>_handler_failed` code.
#[derive(Clone, Copy)]
pub struct SdkHandlerFailed<'a> {
    /// The catalog error code to backfill.
    pub code: &'a str,
    /// Key-value detail pairs backfilled onto the answered error when missing.
    pub extra_details: &'a [(&'a str, &'a str)],
}

enum SdkWaitOutcome {
    Answered(Result<Received, ClientRawError>),
    DeadlineExceeded(CallError),
    Cancelled,
}

async fn wait_sdk_cancelled(token: Option<&CancellationToken>) {
    if let Some(token) = token {
        token.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn sdk_caller_cancelled() -> CallError {
    CallError::from_wire(cancelled_call(
        CancelledBy::Client,
        "the Plugin call was cancelled",
    ))
}

/// Calls an SDK handler over `client` with `method` and `params`, enforcing an
/// optional `deadline` and optional `enclosing` lease bound (sending `$/cancel`
/// if either elapses), mapping a dropped Connection to `unavailable()`, and
/// backfilling `extra_details` onto any answered `handler_failed_code` error
/// (ADRs 0080 and 0104).
///
/// # Errors
///
/// [`CallFailure`] on deadline exceeded, dropped Connection, or answered error.
///
/// # Cancel safety
///
/// Dropping the future leaves the in-flight client request unanswered on the
/// Connection.
pub async fn call_sdk_handler<P: Serialize + Sync>(
    client: &Client,
    clock: &Clock,
    method: &'static str,
    params: &P,
    (deadline, enclosing): (Option<(&Deadline, WaitedFor)>, Option<&Enclosing>),
    unavailable: impl Fn() -> CallError,
    handler_failed: (&str, &[(&str, &str)]),
) -> Result<Received, CallFailure> {
    call_sdk_handler_bounded(
        client,
        clock,
        method,
        params,
        SdkCallBounds {
            deadline,
            enclosing,
            cancel: None,
        },
        unavailable,
        SdkHandlerFailed {
            code: handler_failed.0,
            extra_details: handler_failed.1,
        },
    )
    .await
}

/// Calls an SDK handler over `client` with `method` and `params`, enforcing
/// `bounds` (`deadline`, `enclosing` lease, and caller `cancel`, sending
/// `$/cancel` if any fires), mapping a dropped Connection to `unavailable()`,
/// and backfilling `handler_failed.extra_details` onto any answered
/// `handler_failed.code` error (ADRs 0080 and 0104).
///
/// # Errors
///
/// [`CallFailure`] on deadline exceeded, caller cancellation, dropped
/// Connection, or answered error.
///
/// # Cancel safety
///
/// Dropping the future leaves the in-flight client request unanswered on the
/// Connection; cancelling `bounds.cancel` sends `$/cancel` and returns
/// `call_cancelled`.
pub async fn call_sdk_handler_bounded<P: Serialize + Sync>(
    client: &Client,
    clock: &Clock,
    method: &'static str,
    params: &P,
    bounds: SdkCallBounds<'_>,
    unavailable: impl Fn() -> CallError,
    handler_failed: SdkHandlerFailed<'_>,
) -> Result<Received, CallFailure> {
    let SdkHandlerFailed {
        code: handler_failed_code,
        extra_details,
    } = handler_failed;
    if bounds.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(CallFailure::Unavailable(sdk_caller_cancelled()));
    }
    let mut sent = client
        .send_raw(method, params)
        .await
        .map_err(|_| CallFailure::Unavailable(unavailable()))?;
    let wait_outcome = {
        let answer = sent.answer();
        let timed = async {
            match bounds.deadline {
                Some((deadline, waited_for)) => deadline.within(clock, waited_for, answer).await,
                None => Ok(answer.await),
            }
        };
        let bounded = async {
            match bounds.enclosing {
                Some(enclosing) => enclosing.bound(clock, timed, || None).await,
                None => timed.await,
            }
        };
        tokio::select! {
            biased;
            () = wait_sdk_cancelled(bounds.cancel), if bounds.cancel.is_some() => {
                SdkWaitOutcome::Cancelled
            }
            res = bounded => match res {
                Ok(outcome) => SdkWaitOutcome::Answered(outcome),
                Err(exceeded) => SdkWaitOutcome::DeadlineExceeded(exceeded),
            },
        }
    };
    let outcome = match wait_outcome {
        SdkWaitOutcome::Answered(outcome) => outcome,
        SdkWaitOutcome::DeadlineExceeded(exceeded) => {
            sent.cancel().await;
            return Err(CallFailure::DeadlineExceeded(exceeded));
        }
        SdkWaitOutcome::Cancelled => {
            sent.cancel().await;
            return Err(CallFailure::Unavailable(sdk_caller_cancelled()));
        }
    };
    match outcome {
        Ok(received) => Ok(received),
        Err(ClientRawError::Answered(mut error)) => {
            if error.data.code == handler_failed_code {
                for (key, value) in extra_details {
                    error
                        .data
                        .details
                        .entry((*key).to_owned())
                        .or_insert_with(|| serde_json::Value::String((*value).to_owned()));
                }
            }
            Err(CallFailure::Answered(error))
        }
        Err(_) => Err(CallFailure::Unavailable(unavailable())),
    }
}

/// The timeout setting governing a call to a Plugin of `kind` (ADRs 0033
/// and 0080): `timeout.hook` for a Hook, `timeout.model` for a Model
/// provider, and `timeout.plugin` for every other kind.
#[must_use]
pub fn timeout_setting(kind: &PluginKindName) -> &'static Setting {
    if *kind == PluginKindName::HOOK {
        &TIMEOUT_HOOK
    } else if *kind == PluginKindName::MODEL {
        &TIMEOUT_MODEL
    } else {
        &TIMEOUT_PLUGIN
    }
}

/// The deadline for a call to a Plugin of `kind` under `settings` (or the
/// setting's declared default when `settings` is `None`).
#[must_use]
pub fn deadline_for(kind: &PluginKindName, settings: Option<&Resolved>) -> Deadline {
    Deadline::of_resolved(settings, timeout_setting(kind))
}

/// The wire name of a crawl handler's failure, `handler_failed` (ADR 0093),
/// which the decoder gives a failure that names no code. The protocol's
/// `foxhound` module, which defines it, is Foxhound's alone (ADR 0099).
const CRAWL_HANDLER_FAILED: &str = "handler_failed";

/// What a kind's driver accounts each call to: the Run the call is for,
/// whose Usage the call is charged to and whose Run trace records it.
pub trait Accounts: Send + Sync {
    /// Charges one `plugin_calls` for `call` before it goes.
    ///
    /// # Errors
    ///
    /// The error the call fails with unmade: `limit_reached` when a Limit
    /// holding the Run has nothing left.
    fn call_starts<'call>(
        &'call self,
        call: &'call PluginCall<'call>,
    ) -> BoxFuture<'call, Result<(), CallError>>;

    /// Charges the `plugin_time` of `call`, which ended, and records it in
    /// the Run trace.
    ///
    /// # Errors
    ///
    /// The error the call fails with although it was made: `limit_reached`
    /// when a Limit holding the Run has nothing left of the time.
    fn call_ended<'call>(
        &'call self,
        call: &'call PluginCall<'call>,
    ) -> BoxFuture<'call, Result<(), CallError>>;
}

/// One call into an implementation, as its driver accounts it and the Run
/// trace's `trace/plugin-calls.jsonl` holds it: by implementation and
/// method, with the class the engine gave it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PluginCall<'call> {
    /// The implementation's name, as the setting that chose it names it,
    /// under which Usage counts it.
    pub plugin: &'call str,
    /// The kind's name.
    pub kind: &'static str,
    /// The primitive's method.
    pub method: &'static str,
    /// The class the engine gave the call, from its method ([`Primitive`]).
    #[serde(serialize_with = "class_name")]
    pub class: OperationClass,
    /// How long it took, in whole milliseconds, rounded up: zero before it
    /// went.
    pub time: u64,
    /// The Error code it failed with, when it failed.
    pub failed: Option<&'static str>,
}

impl<'call> PluginCall<'call> {
    /// The call of `primitive` into the implementation `plugin`, before it
    /// goes.
    pub fn of(plugin: &'call str, primitive: Primitive) -> Self {
        Self {
            plugin,
            kind: primitive.kind().name,
            method: primitive.method(),
            class: primitive.class(),
            time: 0,
            failed: None,
        }
    }

    /// The call, once it ended after `took`, with `failed` the Error code
    /// it failed with, if it failed.
    #[must_use]
    pub fn ended(self, took: Duration, failed: Option<&'static str>) -> Self {
        Self {
            time: u64::try_from(took.as_micros().div_ceil(1_000)).unwrap_or(u64::MAX),
            failed,
            ..self
        }
    }
}

/// `class`, as its name.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `serialize_with` passes the field by reference"
)]
fn class_name<S: serde::Serializer>(
    class: &OperationClass,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(class.as_str())
}

/// A primitive of a Plugin kind, one method the engine calls an
/// implementation with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primitive {
    /// The Extractor's `extract.content`.
    ExtractContent,
    /// The Hook's `hook.call`.
    HookCall,
    /// The Notification channel's `notification.send`.
    NotificationSend,
    /// The Secret provider's `secret.resolve`.
    SecretResolve,
}

impl Primitive {
    /// Every primitive of Collie's kinds.
    pub const ALL: [Self; 4] = [
        Self::ExtractContent,
        Self::HookCall,
        Self::NotificationSend,
        Self::SecretResolve,
    ];

    /// Its kind.
    pub fn kind(self) -> &'static PluginKind {
        match self {
            Self::ExtractContent => &EXTRACTOR,
            Self::HookCall => &HOOK,
            Self::NotificationSend => &NOTIFICATION_CHANNEL,
            Self::SecretResolve => &SECRET_PROVIDER,
        }
    }

    /// Its method's name on the wire, with its kind's.
    pub fn method(self) -> &'static str {
        match self {
            Self::ExtractContent => EXTRACT_CONTENT,
            Self::HookCall => HOOK_CALL,
            Self::NotificationSend => NOTIFICATION_SEND,
            Self::SecretResolve => SECRET_RESOLVE,
        }
    }

    /// The class the engine gives each of its calls: reading a page's main
    /// content, running a Hook (whose own Effects are gated and journaled
    /// individually) or resolving a secret changes nothing by itself; sending
    /// a Notification to an external channel is an Effect, so an abandoned
    /// call is reported uncertain and never repeated blindly.
    pub fn class(self) -> OperationClass {
        match self {
            Self::ExtractContent | Self::HookCall | Self::SecretResolve => OperationClass::Read,
            Self::NotificationSend => OperationClass::Effect,
        }
    }
}

/// Why a call into an implementation failed, as its kind's driver reads
/// it (ADR 0129). Each variant holds the error the call fails with.
#[derive(Clone, Debug)]
pub enum Failure {
    /// The process Plugin crashed while it held the call: `plugin_crashed`,
    /// which a call under a lease retries.
    Crashed(CallError),
    /// The Plugin is quarantined for the rest of its run:
    /// `plugin_quarantined`.
    Quarantined(CallError),
    /// The call's deadline passed before its answer came, and the call was
    /// abandoned: `deadline_exceeded`, naming its setting (ADR 0080).
    DeadlineExceeded(CallError),
    /// The implementation answered an Error code the catalog knows, kept.
    Answered(CallError),
    /// An answer the driver cannot take: one that cannot be read, a shape
    /// it refuses or an unknown code, the kind's `<kind>_handler_failed`.
    Malformed(CallError),
    /// The instance carried no call out: it was refused at `hello`, its
    /// host cannot confine it, or it was stopped with its Run or its task.
    Ended(CallError),
    /// The Run's Usage refused the call ([`Accounts`]): `limit_reached`,
    /// before it went or for the time it took.
    Refused(CallError),
}

impl Failure {
    /// The failure of a call whose implementation ended it with `failure`,
    /// `handler_failed` the kind's `<kind>_handler_failed` for it. An
    /// unknown code is logged at `warn` with its text.
    ///
    /// A failure that names no code reaches the driver as `handler_failed`,
    /// which the decoder gives it: that code is a program's crawl handler's
    /// (ADR 0093), never an implementation's, so it is read as no code.
    pub fn of(failure: CallFailure, handler_failed: impl FnOnce() -> CallError) -> Self {
        match failure {
            CallFailure::Answered(answer) => {
                if let Some(definition) = entries::error_code(&answer.data.code)
                    .filter(|definition| definition.name != CRAWL_HANDLER_FAILED)
                {
                    Self::Answered(CallError::new(
                        definition,
                        answer.message,
                        &answer.data.details,
                    ))
                } else {
                    tracing::warn!(
                        code = answer.data.code,
                        message = answer.message,
                        "a Plugin answered with an Error code the catalog does not know"
                    );
                    Self::Malformed(handler_failed())
                }
            }
            CallFailure::Malformed(malformed) => {
                tracing::warn!(%malformed, "a Plugin's answer cannot be read");
                Self::Malformed(handler_failed())
            }
            CallFailure::DeadlineExceeded(error) => Self::DeadlineExceeded(error),
            CallFailure::Refused(error) => Self::Refused(error),
            CallFailure::Unavailable(error) => {
                if error.code() == PLUGIN_CRASHED.name {
                    Self::Crashed(error)
                } else if error.code() == PLUGIN_QUARANTINED.name {
                    Self::Quarantined(error)
                } else {
                    Self::Ended(error)
                }
            }
        }
    }

    /// The error the call fails with.
    pub fn error(&self) -> &CallError {
        match self {
            Self::Crashed(error)
            | Self::Quarantined(error)
            | Self::DeadlineExceeded(error)
            | Self::Answered(error)
            | Self::Malformed(error)
            | Self::Ended(error)
            | Self::Refused(error) => error,
        }
    }

    /// The error the call fails with, taken.
    pub fn into_error(self) -> CallError {
        match self {
            Self::Crashed(error)
            | Self::Quarantined(error)
            | Self::DeadlineExceeded(error)
            | Self::Answered(error)
            | Self::Malformed(error)
            | Self::Ended(error)
            | Self::Refused(error) => error,
        }
    }
}
