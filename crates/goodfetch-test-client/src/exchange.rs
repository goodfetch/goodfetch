//! How both test Clients tell the engine's messages apart. Each end numbers
//! its own requests, so an engine request may carry the id of a call the
//! Client waits on: only a message without a method answers that call.

use goodfetch_protocol::foxhound_names;
use serde_json::{Value, json};

/// The id of the call this message answers, if any.
pub(crate) fn reply_id(message: &Value) -> Option<&Value> {
    if message.get("method").is_some() {
        return None;
    }
    message.get("id")
}

/// The reply to the call `id`, read from `next` past requests, notifications
/// and replies to other calls; `None` when the messages end first.
pub(crate) fn reply_to(id: &Value, next: impl FnMut() -> Option<Value>) -> Option<Value> {
    std::iter::from_fn(next).find(|message| reply_id(message) == Some(id))
}

/// What `handler` answers to `message`, under that request's id; `None` when
/// `message` is no request to a handler, a notification included, or when
/// `handler` gives no answer. Collie's tests take this crate too, so the
/// handler requests' names come from `foxhound_names`, never from the
/// `foxhound` module (ADR 0099).
pub(crate) fn handler_reply(
    message: &Value,
    handler: &mut impl FnMut(&Value) -> Option<Value>,
) -> Option<Value> {
    let method = message.get("method")?.as_str()?;
    if !foxhound_names::HANDLER_REQUESTS.contains(&method) {
        return None;
    }
    let id = message
        .get("id")
        .filter(|id| id.is_string() || id.is_i64())?;
    let mut reply = handler(&message["params"])?;
    reply["jsonrpc"] = json!("2.0");
    reply["id"] = id.clone();
    Some(reply)
}

#[cfg(test)]
mod tests {
    //! Handler framing on both Client transports.

    use super::*;

    /// Dropping the ID makes this a malformed handler call. No notification
    /// of this method exists in the protocol.
    #[test]
    fn a_handler_call_without_an_id_neither_invokes_the_handler_nor_gets_an_answer() {
        let message = json!({
            "jsonrpc": "2.0", "method": "crawl_request.handle",
            "params": {
                "run_id": "run-1", "attempt": 1, "lease_epoch": 1,
                "crawl_request": {
                    "id": "1", "url": "https://shop.test/", "label": "page",
                    "depth": 0, "method": "GET"
                },
                "page_id": "page-1", "tier": "http",
                "session": {"id": "session-1", "proxy_tier": "none", "revalidate": false}
            }
        });

        let reply = handler_reply(&message, &mut |_| panic!("a handler call needs an ID"));

        assert_eq!(reply, None);
    }

    #[test]
    fn a_hook_answer_keeps_a_numeric_looking_string_id_as_text() {
        let message = json!({
            "jsonrpc": "2.0", "id": "41", "method": "crawl_hook.handle",
            "params": {
                "run_id": "run-1", "hook": "stamp", "stage": "before_request",
                "crawl_request": {
                    "id": "1", "url": "https://shop.test/", "label": "page",
                    "depth": 0, "method": "GET"
                },
                "attempt": 1, "lease_epoch": 1, "tier": "http"
            }
        });

        let reply = handler_reply(&message, &mut |_| {
            Some(json!({"result": {"headers": {"X-Hook": "1"}}}))
        });

        assert_eq!(
            reply,
            Some(json!({"jsonrpc": "2.0", "id": "41", "result": {"headers": {"X-Hook": "1"}}}))
        );
    }
}
