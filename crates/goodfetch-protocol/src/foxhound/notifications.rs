//! The Notification events Foxhound adds (ADRs 0027, 0036 and 0095): a
//! Run's Records changed against its Baseline, a Sink behind, failed,
//! paused, recovered or whose destination auth expired, and a Dataset's
//! schema changed. A Collie engine knows them only by name: it loads them
//! in configuration, sets them apart as Foxhound's, and refuses them when
//! used with `not_in_product`.

use crate::catalog::{Entries, ProtocolVersion, SharedType, SharedTypeValue};
use crate::notifications::NotificationEvent;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Defines each Foxhound event as an associated constant of
/// [`NotificationEvent`] and as a value of the catalog's open value list.
macro_rules! foxhound_events {
    ($($constant:ident = $name:literal: $description:literal;)*) => {
        impl NotificationEvent {
            $(
                #[doc = $description]
                pub const $constant: Self = Self::from_static($name);
            )*

            /// Foxhound's Notification events.
            pub const FOXHOUND: &[Self] = &[$(Self::$constant),*];
        }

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
