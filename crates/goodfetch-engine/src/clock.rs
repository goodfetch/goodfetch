//! The `Clock` handle (ADR 0059): the one way the engine reads wall time,
//! reads monotonic time and sleeps until a monotonic moment. Its system
//! version reads the OS and `tokio::time`; its test version,
//! [`Clock::paused`], runs on Tokio's paused clock, wall time being a fixed
//! start plus the time the paused clock advanced, so the two never
//! disagree. Rules that depend on time take a reading as an argument.
//! Wall time is written in two forms: a timestamp at the clock's own
//! precision, as the Audit log, the Usage ledger and the known certificates
//! record it, and a point in time to the millisecond, as a Run and "Needs
//! you" write theirs; both are RFC 3339 in UTC.

use std::time::{Duration, SystemTime};

use goodfetch_protocol::point_in_time;
use jiff::Timestamp;
use tokio::time::Instant;

/// Where the engine reads time.
#[derive(Clone, Copy, Debug)]
pub struct Clock(Source);

#[derive(Clone, Copy, Debug)]
enum Source {
    System,
    Paused {
        wall: SystemTime,
        since: Instant,
        /// Optional slot ID in the wall-clock jump table (ADR 0060); `None`
        /// for plain [`Clock::paused`].
        jump: Option<u64>,
    },
}

/// Controller for deterministic forward and backward wall-clock jumps
/// (`jump_wall`) on a paused [`Clock`] (ADRs 0059 and 0060). Monotonic time
/// (`Clock::now`, `Clock::sleep`, `Clock::sleep_until`) is never perturbed.
/// `disallowed-methods` refuses constructing one outside tests and bench
/// targets.
#[derive(Debug)]
pub struct WallClockControl {
    id: u64,
}

impl WallClockControl {
    /// Creates a wall-clock jump controller starting with zero offset.
    #[expect(
        clippy::new_without_default,
        reason = "WallClockControl::new is banned outside tests via disallowed-methods (ADR 0060)"
    )]
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: crate::sync::wall_offset_alloc(),
        }
    }

    /// Perturbs wall time by `delta_millis` milliseconds (positive jumps
    /// forward, negative jumps backward) without affecting monotonic time.
    pub fn jump_wall(&self, delta_millis: i64) {
        crate::sync::wall_offset_add(self.id, delta_millis);
    }

    /// Cumulative wall-clock offset in milliseconds applied by this controller.
    #[must_use]
    pub fn offset_millis(&self) -> i64 {
        crate::sync::wall_offset_get(self.id)
    }
}

impl Drop for WallClockControl {
    fn drop(&mut self) {
        crate::sync::wall_offset_free(self.id);
    }
}

impl Clock {
    /// The OS's clock, which only `main` builds.
    pub fn system() -> Self {
        Self(Source::System)
    }

    /// The test version: wall time starts at `start` and moves with Tokio's
    /// paused clock. `disallowed-methods` refuses it outside tests and bench
    /// targets.
    ///
    /// # Panics
    ///
    /// Off a Tokio runtime: made before the runtime it runs on, it would
    /// count the real time until that runtime is built as wall time.
    pub fn paused(start: SystemTime) -> Self {
        tokio::runtime::Handle::try_current()
            .expect("invariant: a paused Clock is made on the runtime it runs on");
        Self(Source::Paused {
            wall: start,
            since: monotonic(),
            jump: None,
        })
    }

    /// A paused test clock whose wall time also follows deterministic
    /// forward/backward jumps injected through `control` (`jump_wall`, ADR
    /// 0060), while its monotonic clock (`now`, `sleep`, `sleep_until`) stays
    /// strictly monotonic. `disallowed-methods` refuses it outside tests and
    /// bench targets.
    ///
    /// # Panics
    ///
    /// Off a Tokio runtime, as [`Self::paused`].
    pub fn paused_with_jump(start: SystemTime, control: &WallClockControl) -> Self {
        tokio::runtime::Handle::try_current()
            .expect("invariant: a paused Clock is made on the runtime it runs on");
        Self(Source::Paused {
            wall: start,
            since: monotonic(),
            jump: Some(control.id),
        })
    }

    /// Wall time, in UTC.
    pub fn wall(&self) -> SystemTime {
        match self.0 {
            #[expect(
                clippy::disallowed_methods,
                reason = "the Clock is the one reader of wall time (ADR 0059)"
            )]
            Source::System => SystemTime::now(),
            Source::Paused { wall, since, jump } => {
                let base = wall + monotonic().duration_since(since);
                let offset = jump.map_or(0, crate::sync::wall_offset_get);
                if offset >= 0 {
                    base + Duration::from_millis(offset.unsigned_abs())
                } else {
                    base.checked_sub(Duration::from_millis(offset.unsigned_abs()))
                        .unwrap_or(SystemTime::UNIX_EPOCH)
                }
            }
        }
    }

    /// Wall time as a timestamp, at the clock's own precision.
    ///
    /// # Panics
    ///
    /// When the wall time is outside the years 1 to 9999, which no OS
    /// clock reads.
    pub fn timestamp(&self) -> Timestamp {
        timestamp(self.wall())
    }

    /// Wall time as a point in time, to the millisecond (ADR 0102).
    ///
    /// # Panics
    ///
    /// As [`Self::timestamp`].
    pub fn point_in_time(&self) -> SystemTime {
        to_the_millisecond(self.timestamp())
    }

    /// The wall time `wait` from now as a point in time, to the
    /// millisecond, such as when a domain is next admitted.
    ///
    /// # Panics
    ///
    /// As [`Self::timestamp`].
    pub fn point_in_time_after(&self, wait: Duration) -> SystemTime {
        to_the_millisecond(timestamp(self.wall() + wait))
    }

    /// Monotonic time, which only goes up.
    pub fn now(&self) -> Instant {
        monotonic()
    }

    /// Waits until `moment`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn sleep_until(&self, moment: Instant) {
        tokio::time::sleep_until(moment).await;
    }

    /// Waits for `duration`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn sleep(&self, duration: Duration) {
        self.sleep_until(self.now() + duration).await;
    }
}

/// The RFC 3339 text in UTC of `at`, a point in time the engine holds,
/// such as a "Needs you" item's ID or a list's cursor names.
///
/// # Panics
///
/// When `at` is outside the years 9999 BC to 9999 AD, which no point in
/// time the engine holds is: each came from a clock or from RFC 3339 text.
pub fn rfc3339(at: SystemTime) -> String {
    point_in_time::to_rfc3339(at)
        .expect("invariant: the engine holds no point in time RFC 3339 cannot write")
}

fn timestamp(wall: SystemTime) -> Timestamp {
    Timestamp::try_from(wall).expect("invariant: the clock reads a time jiff can hold")
}

fn to_the_millisecond(at: Timestamp) -> SystemTime {
    SystemTime::from(at.round(jiff::Unit::Millisecond).unwrap_or(at))
}

fn monotonic() -> Instant {
    #[expect(
        clippy::disallowed_methods,
        reason = "the Clock is the one reader of monotonic time (ADR 0059)"
    )]
    Instant::now()
}

#[cfg(test)]
mod tests;
