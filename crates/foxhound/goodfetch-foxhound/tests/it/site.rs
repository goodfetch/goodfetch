//! The site of the crawls whose pages do not matter to what they prove:
//! the Proving ground's plain hosts, where every path is a small page,
//! fetched on a forced `http` tier, so a test with no browser
//! crawls pages that answer (issue 1602: with nothing set, `auto` serves
//! every request on a tier, and no test crawls an unreachable host).

use std::time::Duration;

use goodfetch_test_client::Attached;
use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

/// The Proving ground's seed.
const SEED: u64 = 1602;

/// A running Proving ground, and the engines that crawl it.
pub(crate) struct Site(ProvingGround);

impl Site {
    /// Starts the site.
    pub(crate) fn start(env: &TestEnv) -> Self {
        Self(ProvingGround::start(env, SEED).expect("the Proving ground starts"))
    }

    /// The URL of the page at `path` on `host`, one of the Proving
    /// ground's plain hosts, such as `shop.test`: over plain HTTP, on the
    /// port the Proving ground listens on.
    pub(crate) fn url(&self, host: &str, path: &str) -> String {
        self.0.url(host, path)
    }

    /// The URL of the page at `path` on `shop.test`.
    pub(crate) fn page(&self, path: &str) -> String {
        self.url("shop.test", path)
    }

    /// Fetches `url`, a page of the site, from outside any engine.
    pub(crate) fn fetch(&self, url: &str) -> crate::frontier::Fetched {
        crate::frontier::fetch(&self.0, url)
    }

    /// The settings of a crawl that reaches the site on a forced `http`
    /// tier.
    pub(crate) fn settings(&self) -> Value {
        crate::fetch_tiers::settings(&self.0, &json!({ "fetch": { "tier": "http" } }))
    }

    /// Foxhound's Attached engine as [`crate::attached`] starts it, whose
    /// crawls take [`Site::settings`] where they set none of their own.
    pub(crate) fn engine(&self, env: &TestEnv) -> Attached {
        engine_on(env, &self.0)
    }

    /// [`Site::engine`], with `deadline` bounding each wait for the engine's
    /// output (such as browser launch and teardown on loaded CI runners).
    pub(crate) fn engine_within(&self, env: &TestEnv, deadline: Duration) -> Attached {
        engine_on_within(env, &self.0, deadline)
    }

    /// [`Site::engine`], on a Connection whose `hello` sets `settings`.
    pub(crate) fn engine_setting(&self, env: &TestEnv, settings: &Value) -> Attached {
        crate::attached_setting(env, settings).settings_by_default(&self.settings())
    }
}

/// Foxhound's Attached engine as [`crate::attached`] starts it, whose
/// crawls reach every host of `proving_ground` on a forced `http` tier
/// where they set none of their own: a handler that reads no page still
/// gets one, which a test with no browser has the `http` tier serve.
pub(crate) fn engine_on(env: &TestEnv, proving_ground: &ProvingGround) -> Attached {
    let settings =
        crate::fetch_tiers::settings(proving_ground, &json!({ "fetch": { "tier": "http" } }));
    crate::attached(env).settings_by_default(&settings)
}

/// [`engine_on`], with `deadline` bounding each wait for the engine's output.
pub(crate) fn engine_on_within(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    deadline: Duration,
) -> Attached {
    let settings =
        crate::fetch_tiers::settings(proving_ground, &json!({ "fetch": { "tier": "http" } }));
    crate::attached_with(env, Some(deadline), |_| {}).settings_by_default(&settings)
}

/// The path of `url`, a page of the site, with its query: what a handler
/// tells its pages apart by, whatever port the site listens on.
pub(crate) fn path_of(url: &Value) -> &str {
    url.as_str()
        .and_then(goodfetch_test_support::path_of)
        .unwrap_or_default()
}

/// A test JSON-RPC client connection (`Attached` or `DaemonClient`).
pub(crate) trait JsonRpcClient {
    fn send_message(&mut self, message: &Value);
    fn next_message(&mut self) -> Option<Value>;
}

impl JsonRpcClient for Attached {
    fn send_message(&mut self, message: &Value) {
        self.send(message);
    }

    fn next_message(&mut self) -> Option<Value> {
        self.next()
    }
}

impl JsonRpcClient for goodfetch_test_client::DaemonClient {
    fn send_message(&mut self, message: &Value) {
        self.send(message);
    }

    fn next_message(&mut self) -> Option<Value> {
        self.next()
    }
}

fn send_push(
    client: &mut dyn JsonRpcClient,
    handle: &Value,
    push_id: &str,
    dataset: &str,
    data: Value,
    mut on_interleaved: impl FnMut(Value),
) {
    let records = Value::Array(vec![data]);
    client.send_message(&json!({
        "jsonrpc": "2.0",
        "id": push_id,
        "method": "crawl_request.push",
        "params": {
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": dataset,
            "records": records,
        },
    }));
    loop {
        let message = client
            .next_message()
            .expect("the engine closed before crawl_request.push replied");
        if message["id"] == push_id && message.get("method").is_none() {
            assert!(message.get("result").is_some(), "push failed: {message}");
            break;
        }
        on_interleaved(message);
    }
}

/// Context handed to a handler callback inside [`call_handling`], letting it
/// push Records via `crawl_request.push` while buffering any interleaved
/// messages from the engine.
pub(crate) struct HandlerContext<'a> {
    client: &'a mut dyn JsonRpcClient,
    queued: &'a mut std::collections::VecDeque<Value>,
    pushes: &'a mut u32,
}

impl HandlerContext<'_> {
    /// Pushes `data` into `dataset` for `handle` via `crawl_request.push` and
    /// asserts that the push succeeded.
    pub(crate) fn push(&mut self, handle: &Value, dataset: &str, data: Value) {
        *self.pushes += 1;
        let id = format!("push-{}", self.pushes);
        send_push(self.client, handle, &id, dataset, data, |message| {
            self.queued.push_back(message);
        });
    }
}

/// Calls `method` on `client` under `id` with `params`, passing each
/// `crawl_request.handle` or `crawl_hook.handle` to `handler` with a
/// [`HandlerContext`] for `crawl_request.push` calls, and returns `id`'s reply.
pub(crate) fn call_handling(
    client: &mut impl JsonRpcClient,
    id: impl Into<Value>,
    method: &str,
    params: &Value,
    handler: &mut impl FnMut(&mut HandlerContext<'_>, &Value) -> Option<Value>,
) -> Value {
    let id = id.into();
    client.send_message(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    let mut queued = std::collections::VecDeque::new();
    let mut pushes = 0;
    loop {
        let message = queued.pop_front().unwrap_or_else(|| {
            client
                .next_message()
                .expect("the engine closed before replying")
        });
        let is_handler = matches!(
            message.get("method").and_then(Value::as_str),
            Some("crawl_request.handle" | "crawl_hook.handle")
        );
        if is_handler {
            let mut context = HandlerContext {
                client,
                queued: &mut queued,
                pushes: &mut pushes,
            };
            if let Some(mut reply) = handler(&mut context, &message["params"]) {
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = message["id"].clone();
                client.send_message(&reply);
            }
        } else if message["id"] == id && message.get("method").is_none() {
            return message;
        }
    }
}

/// Pushes `data` into `dataset` for the `crawl_request.handle` message
/// `request` on `engine` via `crawl_request.push`, buffers any interleaved
/// messages into `interleaved`, asserts the push succeeded, and replies `{}` to
/// `request`.
pub(crate) fn push_and_reply(
    engine: &mut Attached,
    request: &Value,
    push_id: &str,
    dataset: &str,
    data: Value,
    interleaved: &mut Vec<Value>,
) {
    send_push(
        engine,
        &request["params"],
        push_id,
        dataset,
        data,
        |message| {
            interleaved.push(message);
        },
    );
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {},
    }));
}

/// The HTML of the page the engine fetched for the request `handle`
/// hands over, as the site sent it: what a handler reads its links from,
/// sending nothing of its own.
pub(crate) fn html_of(inside: &mut crate::frontier::Inside<'_>, handle: &Value) -> String {
    let reply = inside.call(
        "page.formats",
        &json!({ "page_id": handle["page_id"], "formats": { "html": { "kind": "raw" } } }),
    );
    reply["result"]["html"]
        .as_str()
        .unwrap_or_else(|| panic!("no HTML: {reply}"))
        .to_owned()
}
