//! Local admission bounds (`connection.max_pending_calls` and
//! `connection.max_queued_write_bytes`) enforced synchronously before dispatch
//! (ADR 0038).

use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::connection::{
    CONNECTION_MAX_PENDING_CALLS, CONNECTION_MAX_QUEUED_WRITE_BYTES, OverloadedBound,
};
use serde_json::{Map, Value};

use crate::error::{BoundsError, OverloadedError};

/// A Connection's local admission bounds, validated from Settings or explicit
/// overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallBounds {
    /// Maximum calls held waiting for their answer, sent or queued.
    max_pending_calls: usize,
    /// Maximum unwritten bytes held across queued and writer frames; one
    /// oversized call is always admitted when `waiting == 0`.
    max_queued_write_bytes: usize,
}

impl Default for CallBounds {
    fn default() -> Self {
        Self::from_overrides(None, None).expect("invariant: default connection bounds are positive")
    }
}

impl CallBounds {
    /// Parses bounds from a nested Connection settings JSON map (`connection.*`),
    /// using catalog defaults where omitted.
    ///
    /// # Errors
    ///
    /// Returns [`BoundsError::SettingInvalid`] at the run layer when either
    /// bound is not a whole number of `1` or more.
    pub fn from_settings_map(settings: &Map<String, Value>) -> Result<Self, BoundsError> {
        let connection = settings.get("connection");
        let bound = |setting: &Setting| {
            let name = setting
                .name
                .strip_prefix("connection.")
                .expect("invariant: a Connection's bound is a `connection.` setting");
            parse_whole_value(
                setting,
                connection.and_then(|connection| connection.get(name)),
            )
        };
        Ok(Self {
            max_pending_calls: bound(&CONNECTION_MAX_PENDING_CALLS)?,
            max_queued_write_bytes: bound(&CONNECTION_MAX_QUEUED_WRITE_BYTES)?,
        })
    }

    /// Validates explicit optional overrides, substituting catalog defaults for
    /// `None`.
    ///
    /// # Errors
    ///
    /// Returns [`BoundsError::SettingInvalid`] at the run layer when either
    /// override is `Some(0)`.
    pub fn from_overrides(
        max_pending_calls: Option<u64>,
        max_queued_write_bytes: Option<u64>,
    ) -> Result<Self, BoundsError> {
        Ok(Self {
            max_pending_calls: parse_optional_u64(
                &CONNECTION_MAX_PENDING_CALLS,
                max_pending_calls,
            )?,
            max_queued_write_bytes: parse_optional_u64(
                &CONNECTION_MAX_QUEUED_WRITE_BYTES,
                max_queued_write_bytes,
            )?,
        })
    }

    /// Enforced maximum pending calls waiting for an answer.
    #[must_use]
    pub const fn max_pending_calls(self) -> usize {
        self.max_pending_calls
    }

    /// Enforced maximum unwritten queued write bytes.
    #[must_use]
    pub const fn max_queued_write_bytes(self) -> usize {
        self.max_queued_write_bytes
    }

    /// Returns a lazy `connection_overloaded` builder when `pending` reaches
    /// `max_pending_calls`. Build the message after dropping any lock.
    pub fn refuses_pending(self, pending: usize) -> Option<impl FnOnce() -> OverloadedError> {
        (pending >= self.max_pending_calls).then_some(move || OverloadedError {
            bound: OverloadedBound::PendingCalls,
            value: self.max_pending_calls,
            what_failed: format!(
                "the Connection already holds {pending} calls waiting for their answer, sent or queued, its bound, so this call was not sent"
            ),
            fix: format!(
                "Wait for earlier calls to end, or raise `{}` in the connection's settings.",
                CONNECTION_MAX_PENDING_CALLS.name
            ),
        })
    }

    /// Returns a lazy `connection_overloaded` builder when `waiting > 0` and
    /// `waiting + length` exceeds `max_queued_write_bytes`. One oversized frame
    /// is always admitted when `waiting == 0`.
    pub fn refuses_bytes(
        self,
        waiting: usize,
        length: usize,
    ) -> Option<impl FnOnce() -> OverloadedError> {
        (waiting > 0 && waiting.saturating_add(length) > self.max_queued_write_bytes).then_some(
            move || OverloadedError {
                bound: OverloadedBound::QueuedWriteBytes,
                value: self.max_queued_write_bytes,
                what_failed: format!(
                    "the Connection already holds {waiting} bytes waiting to be written to the engine, and this call's {length} would pass its bound of {}, so it was not sent",
                    self.max_queued_write_bytes
                ),
                fix: format!(
                    "Wait for the engine to read earlier calls, or raise `{}` in the connection's settings.",
                    CONNECTION_MAX_QUEUED_WRITE_BYTES.name
                ),
            },
        )
    }
}

fn parse_optional_u64(setting: &Setting, given: Option<u64>) -> Result<usize, BoundsError> {
    let value = given.map(Value::from);
    parse_whole_value(setting, value.as_ref())
}

fn parse_whole_value(setting: &Setting, given: Option<&Value>) -> Result<usize, BoundsError> {
    let value = given.cloned().unwrap_or_else(|| (setting.default)());
    let Some(whole) = value.as_u64().filter(|&n| n >= 1) else {
        let reason = format!("{value} is no whole number of 1 or more");
        let default = (setting.default)();
        let fix = format!(
            "set `{}` to a whole number of 1 or more, or leave it out for its default of {default}",
            setting.name
        );
        return Err(BoundsError::SettingInvalid {
            key: setting.name,
            reason,
            fix,
        });
    };
    Ok(usize::try_from(whole).unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::connection::{
        CONNECTION_MAX_PENDING_CALLS, CONNECTION_MAX_QUEUED_WRITE_BYTES, OverloadedBound,
    };
    use serde_json::{Map, json};

    use super::CallBounds;
    use crate::error::BoundsError;

    #[test]
    fn defaults_match_catalog_settings() {
        let from_default = CallBounds::default();
        let from_map = CallBounds::from_settings_map(&Map::new()).unwrap();
        let from_overrides = CallBounds::from_overrides(None, None).unwrap();

        let expected_pending =
            usize::try_from((CONNECTION_MAX_PENDING_CALLS.default)().as_u64().unwrap()).unwrap();
        let expected_bytes = usize::try_from(
            (CONNECTION_MAX_QUEUED_WRITE_BYTES.default)()
                .as_u64()
                .unwrap(),
        )
        .unwrap();

        assert_eq!(from_default, from_map);
        assert_eq!(from_default, from_overrides);
        assert_eq!(from_default.max_pending_calls(), expected_pending);
        assert_eq!(from_default.max_queued_write_bytes(), expected_bytes);
    }

    #[test]
    fn settings_map_and_overrides_reject_zero_and_non_whole_values() {
        let err_pending = CallBounds::from_overrides(Some(0), None).unwrap_err();
        let BoundsError::SettingInvalid { key, .. } = &err_pending;
        assert_eq!(*key, CONNECTION_MAX_PENDING_CALLS.name);
        let obj = err_pending.to_error_object();
        assert_eq!(obj.data.code, "setting_invalid");
        assert_eq!(obj.data.details["key"], "connection.max_pending_calls");

        let err_bytes = CallBounds::from_overrides(None, Some(0)).unwrap_err();
        let obj = err_bytes.to_error_object();
        assert_eq!(obj.data.code, "setting_invalid");
        assert_eq!(obj.data.details["key"], "connection.max_queued_write_bytes");

        for bad in [json!(0), json!(-5), json!(1.5), json!("10"), json!(null)] {
            let mut root = Map::new();
            root.insert("connection".to_owned(), json!({ "max_pending_calls": bad }));
            let err = CallBounds::from_settings_map(&root).unwrap_err();
            assert_eq!(err.to_error_object().data.code, "setting_invalid");
        }
    }

    #[test]
    fn refuses_pending_and_bytes_while_admitting_one_oversized_frame_when_idle() {
        let bounds = CallBounds::from_overrides(Some(2), Some(64)).unwrap();

        assert!(bounds.refuses_pending(0).is_none());
        assert!(bounds.refuses_pending(1).is_none());
        let pending_err = bounds.refuses_pending(2).expect("must refuse at cap")();
        assert_eq!(pending_err.bound, OverloadedBound::PendingCalls);
        assert_eq!(pending_err.value, 2);
        let pending_obj = pending_err.to_error_object();
        assert_eq!(pending_obj.data.code, "connection_overloaded");
        assert_eq!(pending_obj.data.details["bound"], "pending_calls");
        assert_eq!(pending_obj.data.details["value"], 2);

        // Single oversized message is always admitted when waiting == 0.
        assert!(bounds.refuses_bytes(0, 10_000).is_none());
        // Within limit when waiting > 0 is admitted.
        assert!(bounds.refuses_bytes(32, 32).is_none());
        // Exceeding limit when waiting > 0 is refused.
        let bytes_err = bounds.refuses_bytes(32, 33).expect("must refuse over cap")();
        assert_eq!(bytes_err.bound, OverloadedBound::QueuedWriteBytes);
        assert_eq!(bytes_err.value, 64);
        let bytes_obj = bytes_err.to_error_object();
        assert_eq!(bytes_obj.data.code, "connection_overloaded");
        assert_eq!(bytes_obj.data.details["bound"], "queued_write_bytes");
        assert_eq!(bytes_obj.data.details["value"], 64);
    }
}
