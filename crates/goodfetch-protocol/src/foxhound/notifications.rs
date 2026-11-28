//! The Notification events Foxhound adds (ADRs 0027, 0036 and 0095): a
//! Run's Records changed against its Baseline, a Sink behind, failed,
//! paused, recovered or whose destination auth expired, and a Dataset's
//! schema changed. A Collie engine knows them only by name: it loads them
//! in configuration, sets them apart as Foxhound's, and refuses them when
//! used with `not_in_product`.

use crate::catalog::{Entries, ProtocolVersion, SharedType, SharedTypeValue};
use crate::notifications::NotificationEvent;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Defines each Foxhound event as a free constant of [`NotificationEvent`]
/// in this module (mirroring [`crate::foxhound::error_code`], ADR 0095) and
/// as a value of the catalog's open value list.
macro_rules! foxhound_events {
    ($($constant:ident = $name:literal: $description:literal;)*) => {
        $(
            #[doc = $description]
            pub const $constant: NotificationEvent = NotificationEvent::from_static($name);
        )*

        /// Foxhound's Notification events.
        pub const ALL: &[NotificationEvent] = &[$($constant),*];

        /// Foxhound's events in the catalog's open value list.
        const EVENT_VALUES: &[SharedTypeValue] = &[$(
            SharedTypeValue {
                shared_type: SharedType::NotificationEvent,
                name: $name,
                description: $description,
                arrived_in: ARRIVED_IN,
            },
        )*];
    };
}

foxhound_events! {
    RECORDS_CHANGED = "records_changed": "A Run's Records changed against its Baseline.";
    SINK_BEHIND = "sink_behind": "A Sink fell behind its Run.";
    SINK_FAILED = "sink_failed": "A Sink failed.";
    SINK_PAUSED = "sink_paused": "A Sink was paused.";
    SINK_RECOVERED = "sink_recovered": "A Sink recovered.";
    DATASET_SCHEMA_CHANGED = "dataset_schema_changed": "A Dataset's schema changed.";
    SINK_AUTH_EXPIRED = "sink_auth_expired": "A Sink's destination credential expired or was refused.";
}

/// Foxhound's additions to the attention set: the Foxhound events a channel
/// with no `events` receives (ADRs 0027, 0029 and 0095; issue 1527).
pub const ATTENTION: [NotificationEvent; 3] = [SINK_FAILED, SINK_BEHIND, SINK_AUTH_EXPIRED];

/// Whether `channel` receives `event` on a Foxhound engine: its explicit
/// `events`, or Collie's and Foxhound's attention sets when it names none.
#[must_use]
pub fn channel_receives(
    channel: &crate::notifications::ChannelSettings,
    event: NotificationEvent,
) -> bool {
    channel.receives(event) || (channel.events.is_none() && ATTENTION.contains(&event))
}

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: EVENT_VALUES,
};

#[cfg(test)]
mod tests {
    use crate::catalog::Product;
    use crate::notifications::{is_attention_for, is_default_attention};

    use super::{ALL, ATTENTION};

    #[test]
    fn foxhound_attention_matches_protocol_attention_helpers() {
        for &event in ALL {
            let expected = ATTENTION.contains(&event);
            assert_eq!(is_attention_for(event, Product::Foxhound), expected);
            assert!(!is_attention_for(event, Product::Collie));
            assert_eq!(is_default_attention(event), expected);
        }
    }
}
