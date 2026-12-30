//! Locator handlers (ADR 0085; pitfall B07): `page.add_locator_handler`
//! registers a handler for an overlay locator on a page, armed when its call
//! arrives. Before each attempt of a guarded action, when its locator is
//! visible, the guard yields the page's Gesture turn and sends the Connection
//! the handler request `locator_handler.handle`, then takes its turn again
//! and waits for the locator to become hidden unless `no_wait_after` is true.
//! Handlers run one at a time, their own actions trigger none, and their time
//! counts toward the interrupted action's deadline. A handler that fails (its
//! reply is an error) fails the interrupted action with `page_handler_failed`
//! and stays registered for the next action. Cancelling the subscription
//! removes the handler; when `times` is set, it is removed automatically once
//! it has succeeded that many times.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, Locator, PageId};
use crate::catalog::{
    HandlerRequest, Operation, OperationClass, OperationKind, Reach, Stability, schema_of,
};
use crate::jsonrpc::RequestId;

/// What `page.add_locator_handler` takes: the page, the overlay locator whose
/// visibility triggers the handler before each attempt of a guarded action,
/// and optional `times` and `no_wait_after` switches (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageAddLocatorHandlerParams {
    /// The page on which to register the locator handler.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The locator whose visibility triggers the handler before each attempt
    /// of a guarded action; its `page_id` must match `page_id`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// Maximum number of successful runs before the handler is automatically
    /// removed; unlimited when absent. Must be at least 1 when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub times: Option<u64>,
    /// When `true`, the guard does not wait for `locator` to become hidden
    /// after the handler finishes before continuing the interrupted action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub no_wait_after: Option<bool>,
}

/// What `page.add_locator_handler` answers when its page closes or its
/// `times` limit is reached.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorHandlerEnded {}

/// What `locator_handler.handle` sends to the Client when a registered
/// locator handler's locator is visible before a guarded action attempt
/// (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorHandlerHandleParams {
    /// The id of the `page.add_locator_handler` call whose handler is asked.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: RequestId,
    /// The page whose guarded action triggered the handler.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The locator that became visible.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
}

/// What the handler replies to `locator_handler.handle` once it ended; a
/// failure reply fails the interrupted action with `page_handler_failed`
/// while leaving the handler registered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorHandlerHandled {}

/// `page.add_locator_handler`.
pub const PAGE_ADD_LOCATOR_HANDLER: Operation = Operation {
    name: "page.add_locator_handler",
    description: "Registers a locator handler on the page, armed when the call arrives: Playwright's `page.addLocatorHandler`. The call stays in flight; before each attempt of a guarded action, when `locator` is visible, the guard yields the page's Gesture turn and sends `locator_handler.handle` to the program, then takes its turn again and waits for `locator` to become hidden unless `no_wait_after` is true. Handlers run one at a time, their own actions trigger none, and their time counts toward the action's deadline. A failure reply fails the interrupted action with `page_handler_failed` while keeping the handler registered. Cancelling the call removes the handler; when `times` is given, the handler removes itself after that many successful runs.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::Sequence,
    reach: Reach::SdkOnly,
    params: schema_of::<PageAddLocatorHandlerParams>,
    result: schema_of::<LocatorHandlerEnded>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator_handler.handle`.
pub const LOCATOR_HANDLER_HANDLE: HandlerRequest = HandlerRequest {
    name: "locator_handler.handle",
    description: "Asks a registered locator handler to clear its visible overlay before an attempt of a guarded action; the interrupted action yields the page's Gesture turn while this request runs so the handler's own clicks never deadlock. A failure reply fails the interrupted action with `page_handler_failed` while the handler stays registered.",
    params: schema_of::<LocatorHandlerHandleParams>,
    result: schema_of::<LocatorHandlerHandled>,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        LocatorHandlerEnded, LocatorHandlerHandleParams, LocatorHandlerHandled,
        PageAddLocatorHandlerParams,
    };
    use crate::jsonrpc::RequestId;
    use crate::page::route::{PageHandler, PageHandlerFailedDetails};
    use crate::page::{Locator, PageId};

    #[test]
    fn add_locator_handler_params_round_trip_with_and_without_options() {
        let page_id = PageId("page-1".to_owned());
        let minimal = PageAddLocatorHandlerParams {
            page_id: page_id.clone(),
            locator: Locator::new(page_id.clone(), "#signup-modal"),
            times: None,
            no_wait_after: None,
        };
        let encoded = serde_json::to_value(&minimal).unwrap();
        assert_eq!(
            encoded,
            json!({
                "page_id": "page-1",
                "locator": { "page_id": "page-1", "selector": "#signup-modal" },
            })
        );
        assert_eq!(
            serde_json::from_value::<PageAddLocatorHandlerParams>(encoded).unwrap(),
            minimal
        );

        let full = PageAddLocatorHandlerParams {
            page_id: page_id.clone(),
            locator: Locator::new(page_id, "#signup-modal"),
            times: Some(2),
            no_wait_after: Some(true),
        };
        let encoded_full = serde_json::to_value(&full).unwrap();
        assert_eq!(
            serde_json::from_value::<PageAddLocatorHandlerParams>(encoded_full).unwrap(),
            full
        );
    }

    #[test]
    fn add_locator_handler_params_rejects_unknown_fields() {
        let bad = json!({
            "page_id": "page-1",
            "locator": { "page_id": "page-1", "selector": "#modal" },
            "unexpected": true,
        });
        assert!(serde_json::from_value::<PageAddLocatorHandlerParams>(bad).is_err());
    }

    #[test]
    fn locator_handler_handle_params_and_failure_details_round_trip() {
        let page_id = PageId("page-1".to_owned());
        let params = LocatorHandlerHandleParams {
            id: RequestId::Number(7),
            page_id: page_id.clone(),
            locator: Locator::new(page_id, "#modal"),
        };
        let encoded = serde_json::to_value(&params).unwrap();
        assert_eq!(
            serde_json::from_value::<LocatorHandlerHandleParams>(encoded).unwrap(),
            params
        );
        assert_eq!(
            serde_json::to_value(LocatorHandlerEnded {}).unwrap(),
            json!({})
        );
        assert_eq!(
            serde_json::to_value(LocatorHandlerHandled {}).unwrap(),
            json!({})
        );

        let details = PageHandlerFailedDetails {
            handler: PageHandler::Locator,
            url: "http://2.actionability.test/".to_owned(),
            failure: "dismiss failed".to_owned(),
        };
        let encoded_details = serde_json::to_value(&details).unwrap();
        assert_eq!(encoded_details["handler"], json!("locator"));
        assert_eq!(
            serde_json::from_value::<PageHandlerFailedDetails>(encoded_details).unwrap(),
            details
        );
    }
}
