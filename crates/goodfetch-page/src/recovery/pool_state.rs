//! Pool-session cookie and `localStorage` observation types piggybacked on
//! `page_check.js`'s composed navigation read (#1615).

use serde::{Deserialize, Serialize};

/// Inline `document.cookie` and `localStorage` observation returned by
/// `page_check.js` for a crawl pool Session (#1615).
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct ObservedPoolState {
    pub(crate) origin: Option<String>,
    #[serde(default)]
    pub(crate) cookie: String,
    #[serde(default)]
    pub(crate) items: Vec<(String, String)>,
}

/// Whether a navigation's composed `page_check.js` read also snapshots
/// `document.cookie` and `localStorage` for a crawl pool Session (#1615).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PoolStateWatch {
    #[default]
    Off,
    Observe {
        has_saved_state: bool,
    },
}

/// Pool-state observation flags serialized inline onto `DetectArgument`
/// (`observe_pool_state` and `has_saved_pool_state`).
#[derive(Default, Serialize)]
pub(super) struct PoolStateDetect {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    observe_pool_state: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_saved_pool_state: bool,
}

impl From<PoolStateWatch> for PoolStateDetect {
    fn from(watch: PoolStateWatch) -> Self {
        match watch {
            PoolStateWatch::Off => Self::default(),
            PoolStateWatch::Observe { has_saved_state } => Self {
                observe_pool_state: true,
                has_saved_pool_state: has_saved_state,
            },
        }
    }
}
