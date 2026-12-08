//! The deadlines a call waits under (ADRs 0059, 0080 and 0083): each phase's
//! timeout is a duration setting, such as `timeout.first_byte` or
//! `timeout.navigation`, and a call past it ends with `deadline_exceeded`,
//! one Error code whatever the phase, whose `limit` names the setting, its
//! value and the layer that set it, so its fix is to raise that setting.
//! The fetch tiers and the page's driver (area 5) wait under it; time is the
//! `Clock`'s.
//!
//! Timeouts nest (ADR 0080): a call made inside another inherits its end
//! ([`Enclosing`]), so it may end sooner than its enclosing call but never
//! later, and its `deadline_exceeded` then names that call as `ended_by`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::connection::{
    DEADLINE_EXCEEDED, DeadlineExceededDetails, EnclosingCall, WaitedFor,
};
use goodfetch_protocol::settings::{
    RunOrigin, SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};

use crate::call_error::{CallError, named};
use crate::clock::Clock;
use crate::settings::Resolved;
use tokio::time::Instant;

/// A timeout's deadline, as its setting resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct Deadline {
    limit: SettingLimit,
    duration: Duration,
}

impl Deadline {
    /// The deadline `settings` give the timeout `setting`; `None` when it is
    /// unset or no duration.
    pub fn of(settings: &Resolved, setting: &Setting) -> Option<Self> {
        let effective = settings.effective(setting)?;
        let duration = Duration::from_millis(effective.value.as_u64()?);
        Some(Self {
            limit: SettingLimit {
                key: setting.name.to_owned(),
                value: effective.value.clone(),
                layer: effective.layer,
                origin: effective.origin,
            },
            duration,
        })
    }

    /// The deadline of `millis` the timeout `setting` takes from `layer`,
    /// with no run-layer origin: the default when nothing resolved it. A
    /// call's own `timeout` is [`Self::argument`], which refuses 0.
    pub fn given(setting: &Setting, millis: u64, layer: SettingsLayer) -> Self {
        Self {
            limit: SettingLimit {
                key: setting.name.to_owned(),
                value: millis.into(),
                layer,
                origin: None,
            },
            duration: Duration::from_millis(millis),
        }
    }

    /// The deadline of `millis` the run layer sets for the timeout
    /// `setting` from `origin`, outside the settings a Run resolved: a
    /// crawl Label's own value, which its requests wait under in place of
    /// the Run's (ADR 0104).
    pub fn set(setting: &Setting, millis: u64, origin: RunOrigin) -> Self {
        Self {
            limit: SettingLimit {
                key: setting.name.to_owned(),
                value: millis.into(),
                layer: SettingsLayer::Run,
                origin: Some(origin),
            },
            duration: Duration::from_millis(millis),
        }
    }

    /// The deadline of a call's own `timeout` of `millis`, the timeout
    /// `setting` for that call alone: that setting at the run layer, from
    /// the call's argument (ADRs 0080 and 0083).
    ///
    /// # Errors
    ///
    /// `setting_invalid` for 0, which would end the call at once: its
    /// `limit` names the value refused and its `fix` the null form that
    /// sets no timeout.
    pub fn argument(setting: &Setting, millis: u64) -> Result<Self, CallError> {
        let limit = SettingLimit {
            key: setting.name.to_owned(),
            value: millis.into(),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        };
        if millis == 0 {
            let reason = "a timeout of 0 ms would end the call at once";
            let fix = "give at least 1 ms, or `timeout: null` for no timeout";
            return Err(CallError::new(
                &SETTING_INVALID,
                format!(
                    "The call's `{}`, its `{}`: {reason}; {fix}.",
                    named::parameter("timeout"),
                    named::setting(setting.name),
                ),
                &SettingInvalidDetails {
                    key: setting.name.to_owned(),
                    layer: Some(SettingsLayer::Run),
                    reason: reason.to_owned(),
                    limit: Some(limit),
                    fix: Some(fix.to_owned()),
                },
            ));
        }
        Ok(Self {
            limit,
            duration: Duration::from_millis(millis),
        })
    }

    /// The deadline the timeout `setting` declares as its default, set by
    /// the default layer: a Run whose settings resolve none waits under it,
    /// so it follows the catalog when the default changes.
    ///
    /// # Panics
    ///
    /// When `setting` declares no default in milliseconds, which no timeout
    /// setting does.
    pub fn declared(setting: &Setting) -> Self {
        let millis = (setting.default)()
            .as_u64()
            .expect("invariant: a timeout setting declares its default in milliseconds");
        Self::given(setting, millis, SettingsLayer::Default)
    }

    /// The deadline a Run whose settings resolved as `settings` waits
    /// under for the timeout `setting`: as they resolve it, else the
    /// setting's declared default, as for a Run whose settings resolved
    /// none.
    pub fn of_resolved(settings: Option<&Resolved>, setting: &Setting) -> Self {
        settings
            .and_then(|settings| Self::of(settings, setting))
            .unwrap_or_else(|| Self::declared(setting))
    }

    /// The deadline of a call whose own `timeout` param is `timeout`, the
    /// timeout `setting` for that call alone (ADRs 0080 and 0083): `scope`,
    /// the deadline its scope's settings give, when absent; none when
    /// `null`; else the call's, which is that setting at the run layer.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a `timeout` of 0, as [`Self::argument`] says.
    pub fn of_call(
        scope: &Self,
        setting: &Setting,
        timeout: Option<Option<u64>>,
    ) -> Result<Option<Self>, CallError> {
        match timeout {
            None => Ok(Some(scope.clone())),
            Some(None) => Ok(None),
            Some(Some(millis)) => Self::argument(setting, millis).map(Some),
        }
    }

    /// How long it allows.
    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// The setting that set it, its value and its layer, which an error
    /// at the deadline names.
    pub fn limit(&self) -> &SettingLimit {
        &self.limit
    }

    /// Waits for `work` on `clock` until the deadline passes, then ends it
    /// with `deadline_exceeded`, which says it waited for `waited_for`.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` once the deadline passed first.
    ///
    /// # Cancel safety
    ///
    /// As cancel-safe as `work`.
    pub async fn within<T>(
        &self,
        clock: &Clock,
        waited_for: WaitedFor,
        work: impl Future<Output = T>,
    ) -> Result<T, CallError> {
        let started = clock.now();
        let Some(end) = safe_end(started, self.duration) else {
            return Ok(work.await);
        };
        tokio::select! {
            biased;
            answer = work => Ok(answer),
            () = clock.sleep_until(end) => {
                Err(self.exceeded(waited_for, clock.now() - started))
            }
        }
    }

    /// The `deadline_exceeded` of a call that waited `elapsed` under this
    /// deadline for `waited_for`, which did not come, for a caller that
    /// counts its own time, such as one that leaves some waits out of it.
    pub fn exceeded(&self, waited_for: WaitedFor, elapsed: Duration) -> CallError {
        self.exceeded_seeing(waited_for, elapsed, None)
    }

    /// As [`Self::exceeded`], its `observed` the last state the call saw
    /// before it ended, such as the rows a scroll collection kept.
    pub fn exceeded_seeing(
        &self,
        waited_for: WaitedFor,
        elapsed: Duration,
        observed: Option<String>,
    ) -> CallError {
        CallError::new(
            &DEADLINE_EXCEEDED,
            format!(
                "`{}` ({} ms) passed before the {waited_for} came; raise it, or wait for the right thing.",
                named::setting(&self.limit.key),
                self.limit.value,
            ),
            &DeadlineExceededDetails {
                limit: self.limit.clone(),
                elapsed: millis(elapsed),
                waited_for,
                ended_by: None,
                observed,
            },
        )
    }
}

/// The end an enclosing call sets the calls made inside it (ADR 0080):
/// the call, its timeout and when that timeout passes, read again as it
/// nears, since a hold of the call's clock, a Human pause (ADR 0092) or a
/// handler's wait for a navigation-gate permit (ADR 0093), moves it later.
/// Its clones share it, so it is built once per enclosing call.
#[derive(Clone)]
pub struct Enclosing(Arc<EnclosingEnd>);

/// What an [`Enclosing`]'s clones share.
struct EnclosingEnd {
    limit: SettingLimit,
    call: EnclosingCall,
    ends_at: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl fmt::Debug for Enclosing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Enclosing")
            .field("limit", &self.0.limit)
            .field("call", &self.0.call)
            .field("ends_at", &(self.0.ends_at)())
            .finish()
    }
}

impl Enclosing {
    /// The end of `call`, which waits under `deadline`, as `ends_at` reads
    /// it: an end that only moves later.
    pub fn new(
        deadline: &Deadline,
        call: EnclosingCall,
        ends_at: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(EnclosingEnd {
            limit: deadline.limit.clone(),
            call,
            ends_at: Box::new(ends_at),
        }))
    }

    /// Waits for `work`, a call made inside the enclosing one, on `clock`
    /// until the enclosing call's end, then ends it with
    /// `deadline_exceeded`: its `limit` is the enclosing call's timeout,
    /// its `ended_by` that call and its `observed` what `observe` saw then.
    /// Work that ends first, on its own deadline too, keeps its result.
    ///
    /// # Errors
    ///
    /// What `work` fails with, else `deadline_exceeded` once the enclosing
    /// call's end passed first.
    ///
    /// # Cancel safety
    ///
    /// As cancel-safe as `work`.
    pub async fn bound<T>(
        &self,
        clock: &Clock,
        work: impl Future<Output = Result<T, CallError>>,
        observe: impl FnOnce() -> Option<String>,
    ) -> Result<T, CallError> {
        let started = clock.now();
        if started >= (self.0.ends_at)() {
            return Err(self.exceeded(Duration::ZERO, observe()));
        }
        tokio::select! {
            biased;
            answer = work => answer,
            () = self.passed(clock) => Err(self.exceeded(clock.now() - started, observe())),
        }
    }

    /// Returns once the enclosing call's end passed, sleeping again while
    /// a hold moved it later.
    async fn passed(&self, clock: &Clock) {
        loop {
            let end = (self.0.ends_at)();
            if clock.now() >= end {
                return;
            }
            clock.sleep_until(end).await;
        }
    }

    /// The `deadline_exceeded` of a call made inside the enclosing one that
    /// waited `elapsed` for its answer when the enclosing call's end came.
    fn exceeded(&self, elapsed: Duration, observed: Option<String>) -> CallError {
        CallError::new(
            &DEADLINE_EXCEEDED,
            format!(
                "`{}` ({} ms) of the enclosing `{}` call passed before this call's answer came; raise it, or leave the call more of it.",
                named::setting(&self.0.limit.key),
                self.0.limit.value,
                self.0.call.operation,
            ),
            &DeadlineExceededDetails {
                limit: self.0.limit.clone(),
                elapsed: millis(elapsed),
                waited_for: WaitedFor::ANSWER,
                ended_by: Some(self.0.call.clone()),
                observed,
            },
        )
    }
}

/// Computes `base + duration` without panicking when `duration` overflows
/// `Instant`'s platform range (for example `timeout: u64::MAX` ms on macOS or
/// Windows). Returns `None` when the deadline exceeds monotonic clock range
/// (effectively unbounded).
#[must_use]
pub fn safe_end(base: Instant, duration: Duration) -> Option<Instant> {
    base.checked_add(duration)
}

/// `elapsed` in whole milliseconds, as an error's details count it.
fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
