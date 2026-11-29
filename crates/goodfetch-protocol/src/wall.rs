//! The Wall a page was read past (ADR 0052): its kind and the marker a
//! Record or a Collie page's Provenance carries, a type both Products share
//! (ADR 0095).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The `wall` marker of a page read past a Wall (ADR 0052), which Dataset
/// queries and every Export format filter on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WallMarker {
    /// The Wall's kind.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: WallKind,
    /// The vendor detected, when one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub vendor: Option<String>,
}

/// A Wall's kind (ADR 0052).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WallKind {
    /// A paywall.
    Paywall,
    /// A consent wall.
    ConsentWall,
    /// An ad-blocker wall.
    AdBlockerWall,
}
