//! Pool-session cookie and `localStorage` observation types piggybacked on
//! `page_check.js`'s composed navigation read (#1615).

use serde::{Deserialize, Serialize};

/// Inline `document.cookie` and `localStorage` observation returned by
/// `page_check.js` for a crawl pool Session on a readable non-opaque origin
/// (#1615).
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct ObservedPoolState {
    pub(crate) origin: String,
    #[serde(default)]
    pub(crate) cookie: String,
    #[serde(default)]
    pub(crate) items: Vec<(String, String)>,
}

/// Wire payload deserialized from `page_check.js`'s `pool_state` field (#1615).
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum RawPoolState {
    Observed(ObservedPoolState),
    Unreadable,
}

/// Outcome of inline pool-state observation carried out of [`super::detect`]
/// (#1615).
#[derive(Clone, Debug, Default)]
pub(crate) enum PoolStateRead {
    #[default]
    NotObserved,
    Observed(ObservedPoolState),
    UnknownNeedsCapture,
}

/// Whether a navigation's composed `page_check.js` read also snapshots
/// `document.cookie` and `localStorage` for a crawl pool Session (#1615).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PoolStateWatch {
    #[default]
    Off,
    Observe,
}

/// Pool-state observation flag serialized inline onto `DetectArgument`
/// (`observe_pool_state`).
#[derive(Default, Serialize)]
pub(super) struct PoolStateDetect {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    observe_pool_state: bool,
}

impl From<PoolStateWatch> for PoolStateDetect {
    fn from(watch: PoolStateWatch) -> Self {
        Self {
            observe_pool_state: matches!(watch, PoolStateWatch::Observe),
        }
    }
}
