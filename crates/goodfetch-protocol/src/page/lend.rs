//! Lending a page to a third-party CDP library (`page.lend()`, ADRs 0017,
//! 0067, 0089 and 0099): opens a scoped WebSocket CDP endpoint that presents
//! a browser holding only the lent page's Session, checked by `Host`,
//! `Origin` and a per-attach header token, and closed with
//! `cdp_endpoint.close`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, PageId, SessionId};
use crate::catalog::{
    ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind, Reach, Stability,
    schema_of,
};
use crate::open_value::UnknownValue;

/// A lending endpoint opened on a page via `page.lend`.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct CdpEndpointId(pub String);

/// What `page.lend` takes: the page to lend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageLendParams {
    /// The page to lend.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
}

/// What `page.lend` answers: the lending endpoint's handle ID, WebSocket URL,
/// and authentication headers carrying its per-attach token (ADR 0089).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CdpEndpointOpened {
    /// The opened lending endpoint.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cdp_endpoint_id: CdpEndpointId,
    /// The WebSocket CDP address the library connects to (loopback by default).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The HTTP headers carrying the per-attach token that the library must
    /// send on its WebSocket handshake.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: BTreeMap<String, String>,
}

/// What `cdp_endpoint.close` takes: the lending endpoint to close.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CdpEndpointCloseParams {
    /// The lending endpoint.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cdp_endpoint_id: CdpEndpointId,
}

/// What `cdp_endpoint.close` answers once the lending endpoint is closed and
/// the Session's state is re-applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CdpEndpointClosed {}

/// What `session_reserved` details: the Session that already has an active
/// lending attach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionReservedDetails {
    /// The Session that is already reserved by an open attach.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
}

/// Why a raw CDP attach (`page.lend()`) ended (ADRs 0003, 0079 and 0089),
/// open: a newer engine may report a reason this version does not know,
/// which a reader keeps as received.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum AttachEndReason {
    /// Closed explicitly via `cdp_endpoint.close()` (ADR 0089).
    Closed,
    /// The work item's lease ended (ADR 0089).
    Lease,
    /// The work item's lease ran out before its attempt ended (ADR 0003).
    LeaseLost,
    /// The work item's attempt ended and released its lease (ADR 0003).
    LeaseReleased,
    /// The lent page (or its Session) closed (ADR 0089).
    PageClosed,
    /// The Run ended while the attach was open (ADR 0089).
    RunEnded,
    /// The attach's cut could not be confirmed against the lease (for example,
    /// a Browser host's link dropped or its fail-safe timer expired, or the
    /// engine crashed while the attach was open; ADR 0003).
    Unconfirmed,
    /// A reason a newer engine sent that this version does not know (ADR 0079).
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl AttachEndReason {
    /// Wire and Audit log string form of this end reason.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Unknown(value) => value.as_str(),
            known => crate::wire_name::of(known),
        }
    }
}

pub use crate::run::AttachCutReason;

impl From<AttachEndReason> for AttachCutReason {
    fn from(reason: AttachEndReason) -> Self {
        match reason {
            AttachEndReason::Closed => Self::Closed,
            AttachEndReason::Lease | AttachEndReason::LeaseLost => Self::LeaseLost,
            AttachEndReason::LeaseReleased => Self::LeaseReleased,
            AttachEndReason::PageClosed => Self::PageClosed,
            AttachEndReason::RunEnded => Self::RunEnded,
            AttachEndReason::Unconfirmed | AttachEndReason::Unknown(_) => Self::Unconfirmed,
        }
    }
}

/// What `attach_ended` details: why the raw CDP attach ended and, when bound
/// to a crawl work item, its ID (ADRs 0003 and 0089).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttachEndedDetails {
    /// Why the attach ended (`closed`, `lease`, `lease_lost`, `lease_released`,
    /// `page_closed`, `run_ended`, `unconfirmed`, open).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: AttachEndReason,
    /// The crawl work item whose lease bounded this attach, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub work_item_id: Option<String>,
}

/// A raw CDP attach ended (`closed`, `lease`, `lease_lost`, `lease_released`,
/// `page_closed`, `run_ended`, `unconfirmed`, open; ADRs 0003, 0087 and 0089).
pub const ATTACH_ENDED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "attach_ended",
    description: "The raw CDP attach (`page.lend()`) ended (`closed`, `lease`, `lease_lost`, `lease_released`, `page_closed`, `run_ended`, or `unconfirmed`), including when a work item's lease ended while waiting for the Session's other work items to finish (ADRs 0003 and 0089).",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Session is already reserved for another attach (ADR 0089).
pub const SESSION_RESERVED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "session_reserved",
    description: "The Session already has an open lending attach (`page.lend()`): a second lend on the same Session is refused until the active attach ends so one attach's end never restores state under another (ADR 0089).",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `page.lend`.
pub const PAGE_LEND: Operation = Operation {
    name: "page.lend",
    description: "Opens a scoped WebSocket CDP endpoint for a third-party automation library (Playwright, Puppeteer, Browser Use) showing only the lent page's Session (ADR 0089). Checks `Host`, `Origin` and a per-attach header token, marks the Session `Lent` (refusing a second lend on the Session with `session_reserved`), marks program results unguarded, stops Secret typing while attached, and re-applies Session state when the attach ends. Raises `capability_unavailable` on Firefox, WebKit, or a `stealth` Session without `stealth.allow_runtime`.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<PageLendParams>,
    result: schema_of::<CdpEndpointOpened>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `cdp_endpoint.close`.
pub const CDP_ENDPOINT_CLOSE: Operation = Operation {
    name: "cdp_endpoint.close",
    description: "Ends a Lent page's attach, revokes its token, closes pages the library created, re-applies the Session's state, and returns the Session to `Open`; closing an already-closed endpoint succeeds (ADR 0089).",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<CdpEndpointCloseParams>,
    result: schema_of::<CdpEndpointClosed>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::{AttachCutReason, AttachEndReason, AttachEndedDetails};

    #[rstest]
    #[case::closed(AttachEndReason::Closed, "closed")]
    #[case::lease(AttachEndReason::Lease, "lease")]
    #[case::lease_lost(AttachEndReason::LeaseLost, "lease_lost")]
    #[case::lease_released(AttachEndReason::LeaseReleased, "lease_released")]
    #[case::page_closed(AttachEndReason::PageClosed, "page_closed")]
    #[case::run_ended(AttachEndReason::RunEnded, "run_ended")]
    #[case::unconfirmed(AttachEndReason::Unconfirmed, "unconfirmed")]
    fn attach_end_reason_known_values_round_trip(
        #[case] reason: AttachEndReason,
        #[case] wire: &str,
    ) {
        assert_eq!(reason.as_str(), wire);
        assert_eq!(serde_json::to_value(&reason).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<AttachEndReason>(json!(wire)).unwrap(),
            reason
        );
    }

    #[test]
    fn attach_end_reason_is_open_and_preserves_unknown_values_and_details() {
        let future: AttachEndReason = serde_json::from_value(json!("future_reason")).unwrap();
        assert_eq!(future.as_str(), "future_reason");
        assert_eq!(
            serde_json::to_value(&future).unwrap(),
            json!("future_reason")
        );

        let details: AttachEndedDetails =
            serde_json::from_value(json!({ "reason": "run_ended" })).unwrap();
        assert_eq!(details.reason, AttachEndReason::RunEnded);
        assert_eq!(details.work_item_id, None);

        let schema = schemars::schema_for!(AttachEndReason);
        assert_eq!(schema.get("open"), Some(&json!(true)));
        assert_eq!(
            AttachCutReason::parse("run_ended"),
            Some(AttachCutReason::RunEnded)
        );
        assert_eq!(AttachCutReason::RunEnded.as_str(), "run_ended");
    }
}
