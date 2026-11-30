//! The site of the crawls whose pages do not matter to what they prove:
//! the Proving ground's plain hosts, where every path is a small page,
//! fetched on a forced `http` tier, so a test with no browser
//! crawls pages that answer (issue 1602: with nothing set, `auto` serves
//! every request on a tier, and no test crawls an unreachable host).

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

/// The path of `url`, a page of the site, with its query: what a handler
/// tells its pages apart by, whatever port the site listens on.
pub(crate) fn path_of(url: &Value) -> &str {
    url.as_str()
        .and_then(goodfetch_test_support::path_of)
        .unwrap_or_default()
}

/// Context handed to a handler callback inside [`call_handling`], letting it
/// push Records via `crawl_request.push` while buffering any interleaved
/// messages from the engine.
pub(crate) struct HandlerCtx<'a> {
    engine: &'a mut Attached,
    queued: &'a mut std::collections::VecDeque<Value>,
    pushes: &'a mut u32,
}

impl HandlerCtx<'_> {
    /// Pushes `data` into `dataset` for `handle` via `crawl_request.push` and
    /// asserts that the push succeeded.
    pub(crate) fn push(&mut self, handle: &Value, dataset: &str, data: Value) {
        *self.pushes += 1;
        let id = format!("push-{}", self.pushes);
        let records = Value::Array(vec![data]);
        self.engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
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
            let message = self
                .engine
                .next()
                .expect("the engine closed before crawl_request.push replied");
            if message["id"] == id {
                assert!(message.get("result").is_some(), "push failed: {message}");
                break;
            }
            self.queued.push_back(message);
        }
    }
}

/// Calls `method` on `engine` under `id` with `params`, passing each
/// `crawl_request.handle` or `crawl_hook.handle` to `handler` with a
/// [`HandlerCtx`] for `crawl_request.push` calls, and returns `id`'s reply.
pub(crate) fn call_handling(
    engine: &mut Attached,
    id: &str,
    method: &str,
    params: &Value,
    handler: &mut impl FnMut(&mut HandlerCtx<'_>, &Value) -> Option<Value>,
) -> Value {
    engine.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    let mut queued = std::collections::VecDeque::new();
    let mut pushes = 0;
    loop {
        let message = queued
            .pop_front()
            .unwrap_or_else(|| engine.next().expect("the engine closed before replying"));
        let is_handler = matches!(
            message.get("method").and_then(Value::as_str),
            Some("crawl_request.handle" | "crawl_hook.handle")
        );
        if is_handler {
            let mut ctx = HandlerCtx {
                engine,
                queued: &mut queued,
                pushes: &mut pushes,
            };
            if let Some(mut reply) = handler(&mut ctx, &message["params"]) {
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = message["id"].clone();
                engine.send(&reply);
            }
        } else if message["id"] == id {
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
    let handle = &request["params"];
    let records = Value::Array(vec![data]);
    engine.send(&json!({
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
        let message = engine
            .next()
            .expect("the engine closed before crawl_request.push replied");
        if message["id"] == push_id {
            assert!(message.get("result").is_some(), "push failed: {message}");
            break;
        }
        interleaved.push(message);
    }
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {},
    }));
}

/// Context handed to a handler callback inside [`call_handling_daemon`].
pub(crate) struct DaemonHandlerCtx<'a> {
    client: &'a mut goodfetch_test_client::DaemonClient,
    queued: &'a mut std::collections::VecDeque<Value>,
    pushes: &'a mut u32,
}

impl DaemonHandlerCtx<'_> {
    /// Pushes `data` into `dataset` for `handle` via `crawl_request.push` on a
    /// Daemon connection and asserts that the push succeeded.
    pub(crate) fn push(&mut self, handle: &Value, dataset: &str, data: Value) {
        *self.pushes += 1;
        let id = format!("push-{}", self.pushes);
        let records = Value::Array(vec![data]);
        self.client.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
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
            let message = self
                .client
                .next()
                .expect("the Daemon closed before crawl_request.push replied");
            if message["id"] == id && message.get("method").is_none() {
                assert!(message.get("result").is_some(), "push failed: {message}");
                break;
            }
            self.queued.push_back(message);
        }
    }
}

/// [`call_handling`] over a [`goodfetch_test_client::DaemonClient`].
pub(crate) fn call_handling_daemon(
    client: &mut goodfetch_test_client::DaemonClient,
    id: impl Into<Value>,
    method: &str,
    params: &Value,
    handler: &mut impl FnMut(&mut DaemonHandlerCtx<'_>, &Value) -> Option<Value>,
) -> Value {
    let id = id.into();
    client.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    let mut queued = std::collections::VecDeque::new();
    let mut pushes = 0;
    loop {
        let message = queued
            .pop_front()
            .unwrap_or_else(|| client.next().expect("the Daemon closed before replying"));
        let is_handler = matches!(
            message.get("method").and_then(Value::as_str),
            Some("crawl_request.handle" | "crawl_hook.handle")
        );
        if is_handler {
            let mut ctx = DaemonHandlerCtx {
                client,
                queued: &mut queued,
                pushes: &mut pushes,
            };
            if let Some(mut reply) = handler(&mut ctx, &message["params"]) {
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = message["id"].clone();
                client.send(&reply);
            }
        } else if message["id"] == id && message.get("method").is_none() {
            return message;
        }
    }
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
