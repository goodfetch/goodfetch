//! How long opening a Connection waits for `hello`'s answer (ADRs 0080 and
//! 0083): `timeout.connect`, 30 s or as the project file sets it, or the
//! connection's own `timeout`, in its three states. Past it, the opening fails with `deadline_exceeded`,
//! whose `limit` names `timeout.connect` and the layer that set it.

use std::time::Duration;

use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, WaitedFor};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::settings::{
    RunOrigin, SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer, TIMEOUT_CONNECT,
};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::call::wire_millis;
use crate::error::Error;

/// What a refused connect `timeout` tells its program to give instead.
const TIMEOUT_FIX: &str = "give at least 1 ms, or `.no_timeout()` for no timeout";

/// Provenance of a bounded [`ConnectTimeout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provenance {
    /// `timeout.connect`'s default, 30 s.
    Default,
    /// `timeout.connect` at the run layer, given as an argument.
    Argument,
    /// `timeout.connect` as the project file sets it (ADR 0083).
    Project,
}

/// Internal state of [`ConnectTimeout`], separating the remaining wait duration
/// of the current opening step from the original configured duration and
/// `SettingLimit` provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// As long as it takes.
    Off,
    /// Bounded opening timeout.
    Bounded {
        provenance: Provenance,
        configured: Duration,
        remaining: Duration,
    },
}

/// Resolved deadline data for a bounded opening step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectDeadline {
    /// How long the current opening step may still wait.
    pub(crate) remaining: Duration,
    /// The original configured `timeout.connect` total duration.
    pub(crate) configured: Duration,
    /// Provenance of `configured` (`Default`, `ProjectConfiguration`, or `Run` argument).
    pub(crate) limit: SettingLimit,
}

/// How long opening a Connection waits for the engine to answer `hello`
/// (ADR 0080): `timeout.connect` when left as it is, its default or as the
/// project file sets it, no deadline, or a duration of the connection's
/// own, given as an argument.
///
/// Multi-step openings (such as Daemon handover retries) narrow the remaining
/// wait duration with [`ConnectTimeout::rest`] while preserving the original
/// configured duration and `SettingLimit` provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectTimeout(State);

impl Default for ConnectTimeout {
    /// `timeout.connect`'s default, 30 s.
    fn default() -> Self {
        let configured = default_duration();
        Self(State::Bounded {
            provenance: Provenance::Default,
            configured,
            remaining: configured,
        })
    }
}

impl ConnectTimeout {
    /// Waits for the engine to answer `hello` as long as it takes.
    ///
    /// ```
    /// use goodfetch_collie_client::ConnectTimeout;
    ///
    /// assert!(ConnectTimeout::off().exceeded().is_none());
    /// ```
    #[must_use]
    pub const fn off() -> Self {
        Self(State::Off)
    }

    /// Waits at most `after`: `timeout.connect` at the run layer, given as an
    /// argument.
    ///
    /// ```
    /// use std::time::Duration;
    /// use goodfetch_collie_client::ConnectTimeout;
    ///
    /// assert!(ConnectTimeout::after(Duration::from_secs(5)).check().is_ok());
    /// ```
    #[must_use]
    pub const fn after(after: Duration) -> Self {
        Self(State::Bounded {
            provenance: Provenance::Argument,
            configured: after,
            remaining: after,
        })
    }

    /// Waits at most `after`: `timeout.connect` as the project file sets it,
    /// the one layer that sets it (ADR 0083).
    ///
    /// ```
    /// use std::time::Duration;
    /// use goodfetch_collie_client::ConnectTimeout;
    ///
    /// assert!(ConnectTimeout::project(Duration::from_secs(10)).exceeded().is_some());
    /// ```
    #[must_use]
    pub const fn project(after: Duration) -> Self {
        Self(State::Bounded {
            provenance: Provenance::Project,
            configured: after,
            remaining: after,
        })
    }

    /// Refuses a deadline that would end the opening at once, before
    /// anything starts.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a zero duration, its
    /// `limit` naming `timeout.connect` at the run layer, given as an
    /// argument, and its `fix` the form with no timeout.
    pub fn check(self) -> Result<(), Error> {
        if !matches!(
            self.0,
            State::Bounded {
                provenance: Provenance::Argument,
                configured,
                ..
            } if configured.is_zero()
        ) {
            return Ok(());
        }
        let reason = "a timeout of 0 ms would end the opening at once";
        let details = SettingInvalidDetails {
            key: TIMEOUT_CONNECT.name.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason: reason.to_owned(),
            limit: Some(argument(Duration::ZERO)),
            fix: Some(TIMEOUT_FIX.to_owned()),
        };
        Err(failed(
            &SETTING_INVALID,
            format!(
                "The connection's `timeout`, its `{}`: {reason}; {TIMEOUT_FIX}.",
                TIMEOUT_CONNECT.name
            ),
            &details,
        ))
    }

    /// It, once the project file's `timeout.connect`, `project`, is
    /// taken: that value in place of the default, while a connection's own
    /// `timeout` and no timeout win over it.
    ///
    /// # Errors
    ///
    /// `setting_invalid` at `project_configuration` for a value that is no
    /// whole number of 1 ms or more, whichever state it is in, as the
    /// engine would refuse that value with the rest of the file.
    pub fn with_project(self, project: Option<&Value>) -> Result<Self, Error> {
        let Some(value) = project else {
            return Ok(self);
        };
        let after = match value.as_u64() {
            Some(0) => Err("a timeout of 0 ms would end the opening at once"),
            Some(millis) => Ok(Duration::from_millis(millis)),
            None => Err("it is no whole number of milliseconds"),
        };
        match (after, self.0) {
            (
                Ok(after),
                State::Bounded {
                    provenance: Provenance::Default,
                    ..
                },
            ) => Ok(Self::project(after)),
            (Ok(_), _) => Ok(self),
            (Err(reason), _) => Err(project_refused(value, reason)),
        }
    }

    /// What is left of it once `elapsed` of an opening has passed, which a
    /// later step of the same opening waits within, such as a second
    /// engine's `hello` (ADR 0098). Shrinks only the remaining wait duration
    /// while preserving the original configured duration and `SettingLimit`
    /// provenance.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` when nothing is left, its `limit` naming
    /// `timeout.connect`, its original total duration, and the layer that set
    /// it, as [`ConnectTimeout::exceeded`] gives it.
    pub fn rest(self, elapsed: Duration) -> Result<Self, Error> {
        let State::Bounded {
            provenance,
            configured,
            remaining,
        } = self.0
        else {
            return Ok(self);
        };
        match remaining.checked_sub(elapsed) {
            Some(rest) if !rest.is_zero() => Ok(Self(State::Bounded {
                provenance,
                configured,
                remaining: rest,
            })),
            _ => Err(exceeded(configured, setting_limit(provenance, configured))),
        }
    }

    /// The `deadline_exceeded` an opening fails with once it has passed:
    /// its `limit` names `timeout.connect` and the layer that set it, and
    /// its `waited_for` `hello`. `None` for [`ConnectTimeout::off`], which
    /// never passes.
    #[must_use]
    pub fn exceeded(self) -> Option<Error> {
        self.deadline()
            .map(|deadline| exceeded(deadline.configured, deadline.limit))
    }

    /// [`ConnectTimeout::exceeded`] for a step of an opening that passed
    /// it waiting for `awaited` rather than for the engine's answer, such
    /// as the Daemon an idle one hands over to (ADR 0098): its message
    /// names what it waited for, and its `fix` is `fix`.
    #[must_use]
    pub fn exceeded_awaiting(self, awaited: &str, fix: impl Into<String>) -> Option<Error> {
        self.deadline().map(|deadline| {
            let message = format!(
                "`{}` ({} ms) passed before {awaited}.",
                deadline.limit.key, deadline.limit.value
            );
            deadline_exceeded(deadline.configured, deadline.limit, message).with_fix(fix)
        })
    }

    /// How long the current opening step may still wait; `None` for
    /// [`ConnectTimeout::off`].
    ///
    /// ```
    /// use std::time::Duration;
    /// use goodfetch_collie_client::ConnectTimeout;
    ///
    /// assert_eq!(ConnectTimeout::off().remaining(), None);
    /// assert_eq!(
    ///     ConnectTimeout::after(Duration::from_secs(5)).remaining(),
    ///     Some(Duration::from_secs(5))
    /// );
    /// ```
    #[must_use]
    pub const fn remaining(self) -> Option<Duration> {
        match self.0 {
            State::Off => None,
            State::Bounded { remaining, .. } => Some(remaining),
        }
    }

    /// The deadline of `hello`'s answer, its configured total duration, and
    /// the setting that set it; none for [`ConnectTimeout::off`].
    pub(crate) fn deadline(self) -> Option<ConnectDeadline> {
        match self.0 {
            State::Off => None,
            State::Bounded {
                provenance,
                configured,
                remaining,
            } => Some(ConnectDeadline {
                remaining,
                configured,
                limit: setting_limit(provenance, configured),
            }),
        }
    }
}

/// `timeout.connect`'s default duration from the catalog.
fn default_duration() -> Duration {
    let value = (TIMEOUT_CONNECT.default)();
    Duration::from_millis(
        value
            .as_u64()
            .expect("invariant: `timeout.connect`'s default is whole milliseconds"),
    )
}

/// Builds the [`SettingLimit`] for `provenance` and `configured`.
fn setting_limit(provenance: Provenance, configured: Duration) -> SettingLimit {
    match provenance {
        Provenance::Default => SettingLimit {
            key: TIMEOUT_CONNECT.name.to_owned(),
            value: Value::from(wire_millis(configured)),
            layer: SettingsLayer::Default,
            origin: None,
        },
        Provenance::Argument => argument(configured),
        Provenance::Project => SettingLimit {
            key: TIMEOUT_CONNECT.name.to_owned(),
            value: Value::from(wire_millis(configured)),
            layer: SettingsLayer::ProjectConfiguration,
            origin: None,
        },
    }
}

/// The `deadline_exceeded` of an opening whose `hello` was not answered
/// within `after`, set by `limit`.
pub(crate) fn exceeded(after: Duration, limit: SettingLimit) -> Error {
    let message = format!(
        "`{}` ({} ms) passed before the engine answered `hello`; raise it, or find why the engine does not answer.",
        limit.key, limit.value,
    );
    deadline_exceeded(after, limit, message)
}

/// The `deadline_exceeded` with `message` of an opening that waited
/// `after`, set by `limit`, for `hello`'s answer.
fn deadline_exceeded(after: Duration, limit: SettingLimit, message: String) -> Error {
    let details = DeadlineExceededDetails {
        limit,
        elapsed: wire_millis(after),
        waited_for: WaitedFor::HELLO,
        ended_by: None,
        observed: None,
    };
    failed(&DEADLINE_EXCEEDED, message, &details)
}

/// `timeout.connect` set to `after` at the run layer, given as an
/// argument.
fn argument(after: Duration) -> SettingLimit {
    SettingLimit {
        key: TIMEOUT_CONNECT.name.to_owned(),
        value: Value::from(wire_millis(after)),
        layer: SettingsLayer::Run,
        origin: Some(RunOrigin::Argument),
    }
}

/// The `setting_invalid` of the project file's `timeout.connect` set to
/// `value`, which is wrong for `reason`.
fn project_refused(value: &Value, reason: &str) -> Error {
    let key = TIMEOUT_CONNECT.name;
    let fix = format!("set `{key}` in the project file to at least 1 ms, or remove it for 30 s");
    let details = SettingInvalidDetails {
        key: key.to_owned(),
        layer: Some(SettingsLayer::ProjectConfiguration),
        reason: reason.to_owned(),
        limit: Some(SettingLimit {
            key: key.to_owned(),
            value: value.clone(),
            layer: SettingsLayer::ProjectConfiguration,
            origin: None,
        }),
        fix: Some(fix.clone()),
    };
    failed(
        &SETTING_INVALID,
        format!("The project file's `{key}`, {value}: {reason}; {fix}."),
        &details,
    )
}

/// The failure of `code` with `message` and its `details`, as the engine
/// would answer it.
fn failed(code: &ErrorCodeDefinition, message: String, details: &impl Serialize) -> Error {
    let details: Map<String, Value> = serde_json::to_value(details)
        .and_then(serde_json::from_value)
        .expect("invariant: an Error code's details serialize as an object");
    Error::answered(ErrorObject {
        code: code.group.json_rpc_class(),
        message,
        data: ErrorData {
            code: code.name.to_owned(),
            retryable: code.retryable,
            details,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_preserves_default_provenance_and_configured_total_across_steps() {
        let step1 = ConnectTimeout::default()
            .rest(Duration::from_secs(5))
            .unwrap();
        let step2 = step1.rest(Duration::from_secs(10)).unwrap();
        let deadline = step2.deadline().unwrap();
        assert_eq!(deadline.remaining, Duration::from_secs(15));
        assert_eq!(deadline.configured, Duration::from_secs(30));
        assert_eq!(deadline.limit.layer, SettingsLayer::Default);
        assert_eq!(deadline.limit.origin, None);

        let exceeded = step2.rest(Duration::from_secs(15)).unwrap_err();
        let details: DeadlineExceededDetails = exceeded.details().unwrap();
        assert_eq!(details.waited_for, WaitedFor::HELLO);
        assert_eq!(details.elapsed, 30_000);
        assert_eq!(
            details.limit,
            SettingLimit {
                key: TIMEOUT_CONNECT.name.to_owned(),
                value: Value::from(30_000_u64),
                layer: SettingsLayer::Default,
                origin: None,
            }
        );
    }

    #[test]
    fn rest_preserves_project_provenance_and_configured_total_across_steps() {
        let project = ConnectTimeout::default()
            .with_project(Some(&Value::from(12_000_u64)))
            .unwrap();
        assert_eq!(project, ConnectTimeout::project(Duration::from_secs(12)));
        let step1 = project.rest(Duration::from_secs(3)).unwrap();
        let step2 = step1.rest(Duration::from_secs(4)).unwrap();
        let deadline = step2.deadline().unwrap();
        assert_eq!(deadline.remaining, Duration::from_secs(5));
        assert_eq!(deadline.configured, Duration::from_secs(12));
        assert_eq!(deadline.limit.layer, SettingsLayer::ProjectConfiguration);
        assert_eq!(deadline.limit.origin, None);

        let exceeded = step2.rest(Duration::from_secs(5)).unwrap_err();
        let details: DeadlineExceededDetails = exceeded.details().unwrap();
        assert_eq!(details.waited_for, WaitedFor::HELLO);
        assert_eq!(details.elapsed, 12_000);
        assert_eq!(
            details.limit,
            SettingLimit {
                key: TIMEOUT_CONNECT.name.to_owned(),
                value: Value::from(12_000_u64),
                layer: SettingsLayer::ProjectConfiguration,
                origin: None,
            }
        );

        let awaiting = step2
            .exceeded_awaiting("the replacement Daemon", "check daemon logs")
            .unwrap();
        let awaiting_details: DeadlineExceededDetails = awaiting.details().unwrap();
        assert_eq!(awaiting_details.elapsed, 12_000);
        assert_eq!(
            awaiting_details.limit.layer,
            SettingsLayer::ProjectConfiguration
        );
        assert_eq!(awaiting_details.limit.value, Value::from(12_000_u64));
        assert_eq!(awaiting.fix(), Some("check daemon logs"));
    }

    #[test]
    fn rest_preserves_argument_provenance_and_configured_total() {
        let step1 = ConnectTimeout::after(Duration::from_secs(8))
            .rest(Duration::from_secs(3))
            .unwrap();
        let deadline = step1.deadline().unwrap();
        assert_eq!(deadline.remaining, Duration::from_secs(5));
        assert_eq!(deadline.configured, Duration::from_secs(8));
        assert_eq!(deadline.limit.layer, SettingsLayer::Run);
        assert_eq!(deadline.limit.origin, Some(RunOrigin::Argument));

        let exceeded = step1.rest(Duration::from_secs(6)).unwrap_err();
        let details: DeadlineExceededDetails = exceeded.details().unwrap();
        assert_eq!(details.elapsed, 8_000);
        assert_eq!(
            details.limit,
            SettingLimit {
                key: TIMEOUT_CONNECT.name.to_owned(),
                value: Value::from(8_000_u64),
                layer: SettingsLayer::Run,
                origin: Some(RunOrigin::Argument),
            }
        );
    }

    #[test]
    fn off_stays_unbounded_across_rest_and_project_settings() {
        let off = ConnectTimeout::off()
            .with_project(Some(&Value::from(5_000_u64)))
            .unwrap()
            .rest(Duration::from_secs(999))
            .unwrap();
        assert_eq!(off, ConnectTimeout::off());
        assert!(off.deadline().is_none());
        assert!(off.exceeded().is_none());
        assert!(off.exceeded_awaiting("anything", "fix").is_none());
    }
}
