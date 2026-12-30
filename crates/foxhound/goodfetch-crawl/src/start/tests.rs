//! A crawl through the engine's public interface over the in-memory network
//! (spec #213's Seam 3), on the test `Clock` and `Entropy` with blocking
//! work inline: `crawl.start` with seeds, each work item delivered to a
//! scripted handler as a `crawl_request.handle` request, its outputs
//! committed once in the Run's own file, failures and lost leases retried
//! under the Run's policy, and `run.finish` and `run.abort` answering the
//! Run report's three axes. What the tests read of the run file and the Run
//! index is what the engine wrote.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Entropy (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

mod admission;
mod analysis_budget;
mod blocking_client;
mod byte_batch;
mod continuous;
mod detached;
mod effect_wait;
mod finishing;
mod fixed;
mod given_back;
mod hooks;
mod keep_alive;
mod labels;
mod limits;
mod lost_outcome;
mod masking;
mod metrics;
mod model;
mod needs_you;
mod panics;
mod partition_fences;
mod progress;
mod quality_compare;
mod report;
mod resume;
mod safe_point;
mod scripted_browser;
mod sent_from;
mod sharded_model;
mod single_attempt_parity;
mod staging;
mod start_table;
mod verdict;
mod wal;
mod yield_check;

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::policy::CrawlPolicy;

/// The policy of the tests' crawls: a one-second handler, so a lost lease
/// ends after 11 s of the paused clock.
pub(crate) const POLICY: CrawlPolicy = CrawlPolicy {
    handler_timeout: Duration::from_secs(1),
    retry_max: 2,
    retry_handler_failed: false,
    retry_engine_panicked: true,
    retry_rate_limit: false,
    handler_concurrency: 4,
};

/// What the scripted handler does with one attempt.
#[derive(Clone, Debug)]
pub(crate) enum Reply {
    /// Answers these Records into the Dataset `pages`.
    Records(Vec<Value>),
    /// Fails with this Error code and retryable flag.
    Fails(&'static str, bool),
    /// Fails with this Error code, retryable flag and details.
    FailsWith(&'static str, bool, Value),
    /// Skips its request with this message, as `ctx.skip` does.
    Skips(&'static str),
    /// Fails with `blocked` and this Block cause, as a page the site
    /// refused raises it.
    Blocked(&'static str),
    /// Never answers.
    Silent,
    /// Answers as the inner reply says once this much of the paused clock
    /// passed, as a handler that took that long.
    After(Duration, Box<Reply>),
    /// Sends these calls to the engine from inside the attempt, each
    /// method with its params, waiting for each reply, which
    /// [`Client::replies`] keeps, then answers as the inner reply says.
    Calls(Vec<(&'static str, Value)>, Box<Reply>),
}

/// The Client's end of the engine's Connection.
pub(crate) struct Client {
    lines: Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: i64,
    /// The handler requests the engine sent, as they came.
    pub(crate) handled: Vec<Value>,
    /// The params of each Hook call the engine sent, as they came.
    pub(crate) hooked: Vec<Value>,
    /// The ids of the requests left unanswered.
    pub(crate) silent: Vec<Value>,
    /// Each request and notification the engine sent, as it came, with
    /// the paused clock's reading when it did.
    pub(crate) arrivals: Vec<(Value, Instant)>,
    /// The Records a request left unanswered is answered with once the
    /// engine cancels it: a late commit.
    pub(crate) late: Option<Vec<Value>>,
    /// The replies to the calls a handler sent from inside its attempts,
    /// in order.
    pub(crate) replies: Vec<Value>,
    /// What came while a handler's call from inside its attempt waited for
    /// its reply, read next.
    early: std::collections::VecDeque<Value>,
    /// Replies to concurrent/async client requests whose `id` did not match
    /// the synchronous `Client::call` currently waiting.
    pub(crate) extra_replies: Vec<Value>,
    /// Sequence counter for `crawl_request.push` calls sent by the test helper.
    pushes: usize,
}

impl Client {
    /// A Client on a new Connection through `dialer`, which said nothing
    /// yet.
    pub(crate) async fn dialed(dialer: &transport::InMemoryDialer) -> Self {
        let (reader, writer) = dialer.connect().await.unwrap().split();
        Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
            handled: Vec::new(),
            hooked: Vec::new(),
            silent: Vec::new(),
            arrivals: Vec::new(),
            late: None,
            replies: Vec::new(),
            early: std::collections::VecDeque::new(),
            extra_replies: Vec::new(),
            pushes: 0,
        }
    }

    pub(crate) async fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_vec(message).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
    }

    async fn next(&mut self) -> Option<Value> {
        if let Some(early) = self.early.pop_front() {
            return Some(early);
        }
        self.read().await
    }

    /// The next message off the Connection, past what came early.
    async fn read(&mut self) -> Option<Value> {
        let line = self.lines.next_line().await.unwrap()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// The reply a handler request gets once `reply`'s calls were sent,
    /// each waiting for its own reply, and its waits waited.
    async fn answering(&mut self, mut reply: Reply) -> Reply {
        loop {
            reply = match reply {
                Reply::Calls(calls, then) => {
                    for (method, params) in calls {
                        let inside = format!("inside-{}", self.replies.len());
                        self.send(&json!({ "jsonrpc": "2.0", "id": inside, "method": method, "params": params }))
                            .await;
                        loop {
                            let message = self
                                .read()
                                .await
                                .expect("the engine closed before replying");
                            if message["id"] == json!(inside) {
                                self.replies.push(message);
                                break;
                            }
                            self.early.push_back(message);
                        }
                    }
                    *then
                }
                Reply::After(took, then) => {
                    tokio::time::sleep(took).await;
                    *then
                }
                reply => return reply,
            };
        }
    }

    /// Pushes `records` into `dataset` for the attempt described by `params`
    /// via `crawl_request.push`, buffering any interleaved engine messages in
    /// `self.early`. Returns `false` if the engine closed the connection before
    /// replying (e.g. a Daemon finished draining).
    async fn push_records(&mut self, params: &Value, dataset: &str, records: Vec<Value>) -> bool {
        if records.is_empty() {
            return true;
        }
        self.pushes += 1;
        let id = format!("push-{}", self.pushes);
        let mut line = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "crawl_request.push",
            "params": {
                "run_id": params["run_id"],
                "crawl_request_id": params["crawl_request"]["id"],
                "lease_epoch": params["lease_epoch"],
                "dataset": dataset,
                "records": records,
            },
        }))
        .unwrap();
        line.push(b'\n');
        if self.writer.write_all(&line).await.is_err() {
            return false;
        }
        loop {
            let Some(message) = self.read().await else {
                return false;
            };
            if message["id"] == json!(id) {
                assert!(
                    message.get("result").is_some(),
                    "crawl_request.push failed: {message}"
                );
                return true;
            }
            self.early.push_back(message);
        }
    }

    /// Handles an engine-initiated request or cancel notification, returning
    /// `None` when handled or `Some(message)` when `message` is a reply to a
    /// client call.
    async fn dispatch_engine_message(
        &mut self,
        message: Value,
        handler: &mut impl FnMut(&Value) -> Reply,
    ) -> Option<Value> {
        if message.get("method").is_some() {
            self.arrivals.push((message.clone(), Instant::now()));
        }
        if message.get("method").and_then(Value::as_str) == Some("$/cancel") {
            let cancelled = &message["params"]["id"];
            if self.late.is_some() && self.silent.contains(cancelled) {
                self.send(&json!({ "jsonrpc": "2.0", "id": cancelled, "result": {} }))
                    .await;
            }
            None
        } else if message.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            self.handled.push(message["params"].clone());
            let reply = self.answering(handler(&message["params"])).await;
            match reply {
                Reply::Records(records) => {
                    if self
                        .push_records(&message["params"], "pages", records)
                        .await
                    {
                        self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} }))
                            .await;
                    }
                }
                reply @ (Reply::Fails(..) | Reply::FailsWith(..) | Reply::Blocked(_)) => {
                    self.failing(&message["id"], reply).await;
                }
                Reply::Skips(text) => {
                    self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": { "skipped": { "message": text } } }))
                        .await;
                }
                Reply::Silent => {
                    if let Some(records) = self.late.clone() {
                        self.push_records(&message["params"], "pages", records)
                            .await;
                    }
                    self.silent.push(message["id"].clone());
                }
                Reply::Calls(..) | Reply::After(..) => {
                    unreachable!("invariant: the calls were sent and the waits waited above")
                }
            }
            None
        } else if message.get("method").and_then(Value::as_str) == Some("crawl_hook.handle") {
            self.hooked.push(message["params"].clone());
            match self.answering(handler(&message["params"])).await {
                Reply::Records(_) => {
                    self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} }))
                        .await;
                }
                Reply::Silent => self.silent.push(message["id"].clone()),
                reply => self.failing(&message["id"], reply).await,
            }
            None
        } else {
            Some(message)
        }
    }

    /// Sends the call `method` and answers the engine's handler requests
    /// with `handler` until the call's reply arrives, which it answers. A
    /// `crawl.start` that declares no Dataset declares `pages`, which the
    /// harness pushes every Record into. A Hook call goes to `handler`
    /// too, its params naming the Hook: any `Records` reply returns from
    /// it.
    pub(crate) async fn call(
        &mut self,
        method: &str,
        params: Value,
        handler: &mut impl FnMut(&Value) -> Reply,
    ) -> Value {
        let params = as_sent(method, params);
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        loop {
            let message = self
                .next()
                .await
                .expect("the engine closed before replying");
            if let Some(reply) = self.dispatch_engine_message(message, handler).await {
                if reply["id"] == json!(id) {
                    return reply;
                }
                if reply.get("method").is_none() {
                    self.extra_replies.push(reply);
                }
            }
        }
    }

    /// Sends two calls back-to-back without waiting for the first reply,
    /// handling any engine requests until both replies arrive, and returns
    /// them in request order.
    pub(crate) async fn call_pair(
        &mut self,
        (first_method, first_params): (&str, Value),
        (second_method, second_params): (&str, Value),
        handler: &mut impl FnMut(&Value) -> Reply,
    ) -> (Value, Value) {
        let first_id = self.next_id;
        self.next_id += 1;
        let second_id = self.next_id;
        self.next_id += 1;
        let first_params = as_sent(first_method, first_params);
        let second_params = as_sent(second_method, second_params);
        self.send(&json!({ "jsonrpc": "2.0", "id": first_id, "method": first_method, "params": first_params }))
            .await;
        self.send(&json!({ "jsonrpc": "2.0", "id": second_id, "method": second_method, "params": second_params }))
            .await;
        let (mut first, mut second) = (None, None);
        while first.is_none() || second.is_none() {
            let message = self
                .next()
                .await
                .expect("the engine closed before replying");
            if let Some(reply) = self.dispatch_engine_message(message, handler).await {
                if reply["id"] == json!(first_id) {
                    first = Some(reply);
                } else if reply["id"] == json!(second_id) {
                    second = Some(reply);
                }
            }
        }
        (first.unwrap(), second.unwrap())
    }

    /// Answers the handler request or Hook call `id` with the failure
    /// `reply` says.
    async fn failing(&mut self, id: &Value, reply: Reply) {
        let (code, message, data) = match reply {
            Reply::Fails(code, retryable) => (
                -32003,
                "the handler failed",
                json!({ "code": code, "retryable": retryable }),
            ),
            Reply::FailsWith(code, retryable, details) => {
                let mut data = json!({ "code": code, "retryable": retryable });
                if let (Some(data), Value::Object(details)) = (data.as_object_mut(), details) {
                    data.extend(details);
                }
                (-32005, "the handler failed", data)
            }
            Reply::Blocked(cause) => (
                -32003,
                "the site refused the page",
                json!({ "code": "blocked", "retryable": false, "cause": cause }),
            ),
            reply => unreachable!("invariant: {reply:?} is no failure"),
        };
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message, "data": data } }))
            .await;
    }

    /// Handles engine-initiated requests until `signal` resolves, without
    /// sending extra RPC calls or sleeping on wall/virtual timers.
    pub(crate) async fn drive_until<T>(
        &mut self,
        signal: impl std::future::Future<Output = T>,
        handler: &mut impl FnMut(&Value) -> Reply,
    ) -> T {
        tokio::pin!(signal);
        loop {
            tokio::select! {
                biased;
                ready = &mut signal => return ready,
                message = self.next() => {
                    let message = message.expect("the engine closed before signal resolved");
                    if let Some(unexpected) = self.dispatch_engine_message(message, handler).await {
                        if unexpected.get("method").is_none() {
                            self.extra_replies.push(unexpected);
                        } else {
                            self.early.push_back(unexpected);
                        }
                    }
                }
            }
        }
    }

    /// Waits for a reply with string `id` sent earlier via [`Self::send`],
    /// returning it immediately if already captured in [`Self::extra_replies`].
    pub(crate) async fn wait_for_reply(
        &mut self,
        id: &str,
        handler: &mut impl FnMut(&Value) -> Reply,
    ) -> Value {
        if let Some(pos) = self
            .extra_replies
            .iter()
            .position(|reply| reply["id"] == json!(id))
        {
            return self.extra_replies.remove(pos);
        }
        loop {
            let message = self
                .next()
                .await
                .expect("the engine closed before expected reply arrived");
            if let Some(reply) = self.dispatch_engine_message(message, handler).await {
                if reply["id"] == json!(id) {
                    return reply;
                }
                if reply.get("method").is_none() {
                    self.extra_replies.push(reply);
                }
            }
        }
    }

    /// Reads engine-initiated messages until `ready(&self.arrivals)` becomes
    /// true, handling any interleaved requests without polling or sleeping.
    pub(crate) async fn wait_for_arrivals(
        &mut self,
        mut ready: impl FnMut(&[(Value, Instant)]) -> bool,
        handler: &mut impl FnMut(&Value) -> Reply,
    ) {
        while !ready(&self.arrivals) {
            let message = self
                .next()
                .await
                .expect("the engine closed before expected notifications arrived");
            if let Some(unexpected) = self.dispatch_engine_message(message, handler).await {
                self.early.push_back(unexpected);
            }
        }
    }

    pub(crate) async fn close(&mut self) {
        self.writer.shutdown().await.unwrap();
        while self.next().await.is_some() {}
    }
}

/// Writes `policy` as the user configuration of the test's home, the way a
/// test sets short durations (ADR 0059).
pub(crate) fn configure(env: &TestEnv, policy: CrawlPolicy) {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\ntimeout.handler = {}\ncrawl.retry.max = {}\ncrawl.retry.handler_failed = {}\ncrawl.retry.engine_panicked = {}\ncrawl.handler.concurrency = {}\npoliteness.domain.concurrency = 64\npoliteness.domain.delay = 0\n",
            policy.handler_timeout.as_millis(),
            policy.retry_max,
            policy.retry_handler_failed,
            policy.retry_engine_panicked,
            policy.handler_concurrency,
        ),
    )
    .unwrap();
}

/// What the tests' engine runs on: the test's home, configured with
/// [`POLICY`], the test `Clock` and `Entropy`, and blocking work inline.
/// Made on the runtime the engine runs on, as the paused `Clock` must be.
pub(crate) fn dependencies(env: &TestEnv, run_state: RunStateOptions) -> Dependencies {
    configure(env, POLICY);
    default_dependencies(env, run_state)
}

/// The same, with the settings' defaults: a 60 s handler, so a 70 s lease.
pub(crate) fn default_dependencies(env: &TestEnv, run_state: RunStateOptions) -> Dependencies {
    Dependencies {
        environment: std::collections::BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state,
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

thread_local! {
    /// The site settings the test's last `crawl.start` went out with, which
    /// its later resumes go out with too: a resume's settings are the
    /// Run's from then on, so it names the forced tier again.
    static SITE_SETTINGS: std::cell::RefCell<Option<(Value, Value)>> =
        const { std::cell::RefCell::new(None) };
}

/// `params` of a call of `method` as the harness sends it. A `crawl.start`
/// that declares no Dataset declares `pages`, which the harness pushes
/// every Record into; one that sets no `fetch.tier` forces `http`, the one
/// tier an engine with no browser pages serves every request on; and one
/// that sets no `network.resolve` maps each seed's host to the Memory
/// site's address, so no name is looked up. A `run.resume` or a
/// `run.retry_failed` that sets neither goes out with the last
/// `crawl.start`'s.
pub(crate) fn as_sent(method: &str, mut params: Value) -> Value {
    match method {
        "crawl.start" => {}
        "run.resume" | "run.retry_failed" => {
            if let Some((tier, resolve)) = SITE_SETTINGS.with_borrow(Clone::clone) {
                if params["settings"]["fetch"].get("tier").is_none() {
                    params["settings"]["fetch"]["tier"] = tier;
                }
                if params["settings"]["network"].get("resolve").is_none() {
                    params["settings"]["network"]["resolve"] = resolve;
                }
            }
            return params;
        }
        _ => return params,
    }
    if params.get("datasets").is_none() {
        params["datasets"] = json!([{ "name": "pages" }]);
    }
    if params["settings"]["fetch"].get("tier").is_none() {
        params["settings"]["fetch"]["tier"] = json!("http");
    }
    if params["settings"]["network"].get("resolve").is_none() {
        let hosts: Vec<String> = params["seeds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|seed| {
                seed["url"]
                    .as_str()
                    .or_else(|| seed["sitemap"].as_str())
                    .or_else(|| seed["syndication"].as_str())
            })
            .filter_map(|url| url.split("://").nth(1)?.split(['/', ':', '?', '#']).next())
            .map(str::to_owned)
            .collect();
        params["settings"]["network"]["resolve"] =
            goodfetch_memory_site::resolve(hosts.iter().map(String::as_str));
    }
    SITE_SETTINGS.set(Some((
        params["settings"]["fetch"]["tier"].clone(),
        params["settings"]["network"]["resolve"].clone(),
    )));
    params
}

/// The path of the one sitemap [`page`]'s site serves, which lists
/// the first three pages [`seeds`] names.
pub(crate) const SITEMAP: &str = "/sitemap.xml";

/// The path whose fetch panics, inside the attempt that fetches it, as a
/// bug in the engine would (issue 2285).
pub(crate) const PANICS: &str = "/panics";

/// The paths whose answer carries a `Retry-After`: `/retry-after/<status>/<form>`
/// answers `status`, a 3xx's `location` being `/target`, with the value
/// `form` names (ADR 0118): `soon`, which does not parse, `zero`, `0`, or
/// `past`, an HTTP-date a minute before the test's start.
pub(crate) const RETRY_AFTER: &str = "/retry-after/";

/// The status and `Retry-After` value [`RETRY_AFTER`]'s `path` names.
fn retry_after(path: &str) -> Option<(u16, &'static str)> {
    let (status, form) = path.strip_prefix(RETRY_AFTER)?.split_once('/')?;
    let value = match form {
        "soon" => "soon",
        "zero" => "0",
        "past" => "Mon, 05 Jan 2026 08:59:00 GMT",
        _ => return None,
    };
    Some((status.parse().ok()?, value))
}

/// The page of the site every crawl of the harness fetches from memory, a
/// Memory site with no robots.txt, at `url`: every URL but [`SITEMAP`],
/// [`PANICS`] and [`RETRY_AFTER`]'s answers one small document.
fn page(url: &goodfetch_memory_site::Url) -> goodfetch_memory_site::Page {
    use goodfetch_memory_site::Page;
    const PAGE: &str =
        "<!doctype html><html><head><title>Page</title></head><body><h1>Page</h1></body></html>";
    let path = url.path();
    match (path, retry_after(path)) {
        (PANICS, _) => panic!("the test's site panics in the attempt that fetches {PANICS}"),
        (SITEMAP, _) => Page::new(200, "application/xml", SITEMAP_XML),
        ("/feeds/rss2.xml", _) => Page::new(200, "application/rss+xml; charset=utf-8", RSS2_XML),
        ("/feeds/rss1.xml", _) => Page::new(200, "application/rdf+xml; charset=utf-8", RSS1_XML),
        ("/feeds/atom.xml", _) => Page::new(200, "application/atom+xml; charset=utf-8", ATOM_XML),
        ("/feeds/broken.xml", _) => {
            Page::new(200, "application/rss+xml; charset=utf-8", "<rss><channel>")
        }
        (_, Some((status, value))) => {
            let page = Page::html(PAGE)
                .with_status(status)
                .with_header("retry-after", value);
            if (300..400).contains(&status) {
                page.with_header("location", "/target")
            } else {
                page
            }
        }
        _ => Page::html(PAGE),
    }
}

/// The sitemap at [`SITEMAP`]: the first three pages [`seeds`] names.
const SITEMAP_XML: &str = concat!(
    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
    r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
    "<url><loc>https://shop.test/page/1</loc></url>",
    "<url><loc>https://shop.test/page/2</loc></url>",
    "<url><loc>https://shop.test/page/3</loc></url>",
    "</urlset>",
);

const RSS2_XML: &str = concat!(
    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
    r#"<rss version="2.0"><channel><title>News</title>"#,
    "<item><link>https://shop.test/articles/1</link></item>",
    "<item><link>https://shop.test/about</link></item>",
    "<item><link>https://other.test/articles/9</link></item>",
    "</channel></rss>",
);

const RSS1_XML: &str = concat!(
    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
    r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns="http://purl.org/rss/1.0/">"#,
    r#"<item rdf:about="https://shop.test/articles/2"><link>https://shop.test/articles/2</link></item>"#,
    "</rdf:RDF>",
);

const ATOM_XML: &str = concat!(
    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
    r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>Atom</title>"#,
    r#"<entry><link rel="alternate" href="https://shop.test/authors/1"/></entry>"#,
    "</feed>",
);

/// The fetch tiers of the harness's engine, serving [`page`]'s site from
/// memory.
pub(crate) fn tiers() -> goodfetch_fetch_tier::FetchTiers {
    goodfetch_memory_site::MemorySite::new(page).tiers()
}

/// A Foxhound engine composed of the engine's operations, the Frontier's
/// per-domain queues, the Session pool's and the Datasets' tables and the
/// crawl's, fetching [`page`]'s site from memory.
pub(crate) fn engine() -> Engine {
    engine_with(tiers())
}

/// [`engine`], composed around the caller's [`goodfetch_fetch_tier::FetchTiers`]
/// handle so tests can inspect [`goodfetch_fetch_tier::FetchTiers::table_counts`].
pub(crate) fn engine_with(tiers: goodfetch_fetch_tier::FetchTiers) -> Engine {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(super::contribution(tiers, goodfetch_sink::Sinks::new()));
    Engine::new(identity, &composition).unwrap()
}

/// Runs the engine on the `Dependencies` that `dependencies` makes on the
/// runtime while `talk` drives its Client from `hello` on, then closes the
/// Connection. The test `tracing` subscriber, timed by their `Clock`, writes
/// the dispatch records into the test's exercise record (ADR 0072).
pub(crate) fn crawl<T>(
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> T {
    crawl_fenced(dependencies, talk).0
}

/// [`crawl`], which also answers the fencing model's transitions `lease`
/// traced, each as its fields, in order.
pub(crate) fn crawl_fenced<T>(
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> (T, Vec<Value>) {
    crawl_on(&engine(), dependencies, talk)
}

/// [`crawl_fenced`], on `engine`.
pub(crate) fn crawl_on<T>(
    engine: &Engine,
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> (T, Vec<Value>) {
    connected_on(engine, &json!({}), dependencies, talk)
}

/// [`crawl`], on a Connection whose `hello` sets `settings`, its own, which
/// each crawl it starts takes beneath its own (ADR 0083).
pub(crate) fn crawl_connected<T>(
    settings: &Value,
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> T {
    connected_on(&engine(), settings, dependencies, talk).0
}

/// [`crawl_on`], on a Connection whose `hello` sets `settings`.
pub(crate) fn connected_on<T>(
    engine: &Engine,
    settings: &Value,
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> (T, Vec<Value>) {
    connected_with_handlers(engine, settings, &json!({}), dependencies, talk)
}

/// [`crawl_on`] on a real-time (unpaused) current-thread Tokio runtime, for
/// tests that drive real OS loopback TCP sockets without virtual clock
/// advances (on macOS `kqueue`, Tokio's paused clock auto-advances timers
/// before a kernel loopback TCP handshake completes).
pub(crate) fn crawl_on_real_time<T>(
    engine: &Engine,
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> (T, Vec<Value>) {
    connected_with_handlers_on_runtime(
        &goodfetch_test_support::real_time_runtime(),
        engine,
        &json!({}),
        &json!({}),
        dependencies,
        talk,
    )
}

/// [`crawl_on`], on a Connection whose `hello` sets `settings` and `handlers`.
pub(crate) fn connected_with_handlers<T>(
    engine: &Engine,
    settings: &Value,
    handlers: &Value,
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> (T, Vec<Value>) {
    connected_with_handlers_on_runtime(
        &goodfetch_test_support::runtime(),
        engine,
        settings,
        handlers,
        dependencies,
        talk,
    )
}

fn connected_with_handlers_on_runtime<T>(
    runtime: &tokio::runtime::Runtime,
    engine: &Engine,
    settings: &Value,
    handlers: &Value,
    dependencies: impl FnOnce() -> Dependencies,
    talk: impl AsyncFnOnce(&mut Client) -> T,
) -> (T, Vec<Value>) {
    let (layer, transitions) = Transitions::new();
    let answer = runtime.block_on(async {
        let dependencies = dependencies();
        let clock = dependencies.clock;
        let _subscriber = tracing::subscriber::set_default(
            goodfetch_test_support::subscriber(move || clock.wall()).with(layer),
        );
        let (network, dialer) = transport::in_memory();
        let client = async {
            let mut client = Client::dialed(&dialer).await;
            let hello = client
                .call(
                    "hello",
                    json!({
                        "protocol_version": "0.1",
                        "surface": "rust",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                        "settings": settings,
                        "handlers": handlers,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(hello["result"]["product"], "foxhound");
            let answer = talk(&mut client).await;
            client.close().await;
            answer
        };
        let (served, answer) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client
        );
        served.unwrap();
        answer
    });
    (answer, transitions.try_iter().collect())
}

/// The `tracing` layer that keeps each event under `lease`'s target as a
/// map of its fields.
pub(crate) struct Transitions(mpsc::Sender<Value>);

impl Transitions {
    /// The layer, and where its events go.
    pub(crate) fn new() -> (Self, mpsc::Receiver<Value>) {
        let (sender, receiver) = mpsc::channel();
        (Self(sender), receiver)
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Transitions {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != crate::lease::TARGET {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let _ = self.0.send(Value::Object(fields.0));
    }
}

#[derive(Default)]
struct Fields(serde_json::Map<String, Value>);

impl tracing::field::Visit for Fields {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0.insert(field.name().to_owned(), json!(value));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_owned(), json!(value));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_owned(), json!(format!("{value:?}")));
    }
}

/// The transitions `transitions` holds for the lease of epoch `epoch`, as
/// `transition` and, when one is given, `reason`.
pub(crate) fn of_epoch(transitions: &[Value], epoch: u64) -> Vec<String> {
    transitions
        .iter()
        .filter(|transition| transition["lease_epoch"] == json!(epoch))
        .map(|transition| match transition["reason"].as_str() {
            Some(reason) => format!("{} {reason}", transition["transition"].as_str().unwrap()),
            None => transition["transition"].as_str().unwrap().to_owned(),
        })
        .collect()
}

pub(crate) fn seeds(count: usize) -> Value {
    let seeds: Vec<Value> = (1..=count)
        .map(|page| json!({ "url": format!("https://shop.test/page/{page}"), "label": "page" }))
        .collect();
    Value::Array(seeds)
}

/// The run file of `run_id` in the test's home, as the engine left it.
pub(crate) fn run_file(env: &TestEnv, run_id: &str) -> Connection {
    Connection::open(run_folder(env, run_id).join("run.sqlite")).unwrap()
}

pub(crate) fn run_folder(env: &TestEnv, run_id: &str) -> PathBuf {
    env.home().join("1").join("runs").join(run_id)
}

/// Each committed Record's Dataset, number, work item and data, in order.
pub(crate) fn records(connection: &Connection) -> Vec<(String, i64, String, Value)> {
    let mut statement = connection
        .prepare("SELECT dataset, number, work_item, data FROM records ORDER BY dataset, number")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                serde_json::from_str(&row.get::<_, String>(3)?).unwrap(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Each work item's ID, status, attempts and last Error code, in order.
pub(crate) fn work_items(connection: &Connection) -> Vec<(String, String, i64, Option<String>)> {
    let mut statement = connection
        .prepare("SELECT id, status, attempts, error_code FROM work_items ORDER BY position")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

pub(super) fn page_of(params: &Value) -> String {
    params["crawl_request"]["url"].as_str().unwrap().to_owned()
}

/// Each delivered work item's page and attempt, in order.
pub(super) fn delivered(client: &Client) -> Vec<(String, u64)> {
    client
        .handled
        .iter()
        .map(|params| (page_of(params), params["attempt"].as_u64().unwrap()))
        .collect()
}

/// Answers each page with one Record naming it.
pub(super) fn answer_all(params: &Value) -> Reply {
    Reply::Records(vec![json!({ "page": page_of(params) })])
}

/// Answers the first seed's page with its Record, leaving every other
/// page unanswered.
pub(super) fn first_only(params: &Value) -> Reply {
    if page_of(params).ends_with("/1") {
        answer_all(params)
    } else {
        Reply::Silent
    }
}

/// Starts the crawl of `start`, whose first seed's page alone is answered,
/// and pauses its Run once that page's Record is committed, resuming it
/// until then; answers the pause that held.
pub(super) async fn paused_after_its_first_page(
    client: &mut Client,
    env: &TestEnv,
    start: Value,
) -> Value {
    let run_id = start["run_id"].as_str().unwrap().to_owned();
    client.call("crawl.start", start, &mut first_only).await;
    loop {
        while !client.handled.iter().any(|p| page_of(p).ends_with("/1")) {
            let message = client
                .next()
                .await
                .expect("the engine closed before delivering page 1");
            let _ = client
                .dispatch_engine_message(message, &mut first_only)
                .await;
        }
        let paused = client
            .call("run.pause", json!({ "run_id": run_id }), &mut first_only)
            .await;
        if records(&run_file(env, &run_id)).len() == 1 {
            return paused;
        }
        client.handled.clear();
        client
            .call("run.resume", json!({ "run_id": run_id }), &mut first_only)
            .await;
    }
}

/// Covers: `story:3-41`, `operation:crawl.start`, `operation:run.finish`
#[test]
fn a_crawls_seeds_reach_the_handler_and_their_records_commit_once() {
    let env = TestEnv::new();

    let (started, report) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({ "run_id": "shop", "seeds": seeds(3), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler =
                |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
            let report = client
                .call("run.finish", json!({ "run_id": "shop" }), &mut handler)
                .await;
            (started, report)
        },
    );

    let file = run_file(&env, "shop");
    assert_eq!(
        (
            &started["result"],
            (
                &report["result"]["lifecycle"],
                &report["result"]["verdict"],
                &report["result"]["completeness"]
            ),
            records(&file),
        ),
        (
            &json!({
                "run_id": "shop",
                "started_as": "new",
                "lifecycle": "running",
                "needs": "foxhound",
                "seeds": [
                    { "kind": "added", "id": "1", "url": "https://shop.test/page/1" },
                    { "kind": "added", "id": "2", "url": "https://shop.test/page/2" },
                    { "kind": "added", "id": "3", "url": "https://shop.test/page/3" },
                ],
            }),
            (&json!("finished"), &json!("verified"), &json!("complete")),
            vec![
                (
                    "pages".to_owned(),
                    1,
                    "1".to_owned(),
                    json!({ "page": "https://shop.test/page/1" })
                ),
                (
                    "pages".to_owned(),
                    2,
                    "2".to_owned(),
                    json!({ "page": "https://shop.test/page/2" })
                ),
                (
                    "pages".to_owned(),
                    3,
                    "3".to_owned(),
                    json!({ "page": "https://shop.test/page/3" })
                ),
            ],
        )
    );
}

/// Covers: `story:3-41`
#[test]
fn a_handler_failure_that_is_retryable_is_tried_again_and_commits_once() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "retry", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| match params["attempt"].as_u64() {
                Some(1) => Reply::Fails("retry_requested", true),
                _ => Reply::Records(vec![json!({ "attempt": "second" })]),
            };
            client
                .call("run.finish", json!({ "run_id": "retry" }), &mut handler)
                .await
        },
    );

    let file = run_file(&env, "retry");
    assert_eq!(
        (records(&file), work_items(&file)),
        (
            vec![(
                "pages".to_owned(),
                1,
                "1".to_owned(),
                json!({ "attempt": "second" })
            )],
            vec![("1".to_owned(), "succeeded".to_owned(), 2, None)],
        )
    );
}

/// A handler's own failure is a bug that fails the same way each time, so
/// it is not retried by default (ADR 0093).
///
/// Covers: `error:handler_failed`
#[test]
fn a_handlers_own_failure_commits_nothing_and_is_not_retried() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "bug", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |_: &Value| Reply::Fails("handler_failed", true);
            client
                .call("run.finish", json!({ "run_id": "bug" }), &mut handler)
                .await
        },
    );

    let file = run_file(&env, "bug");
    assert_eq!(
        (records(&file), work_items(&file)),
        (
            Vec::new(),
            vec![(
                "1".to_owned(),
                "failed".to_owned(),
                1,
                Some("handler_failed".to_owned())
            )],
        )
    );
}

/// A handler that never answers loses its lease; the work item is tried
/// again, and the late answer of the lost attempt commits nothing.
///
/// Covers: `story:3-41`
#[test]
fn a_handler_that_never_answers_loses_its_lease_and_its_late_answer_commits_nothing() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "hung", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| match params["attempt"].as_u64() {
                Some(1) => Reply::Calls(
                    vec![(
                        "crawl_request.push",
                        json!({
                            "run_id": params["run_id"],
                            "crawl_request_id": params["crawl_request"]["id"],
                            "lease_epoch": params["lease_epoch"],
                            "dataset": "pages",
                            "records": [{ "answer": "late" }],
                        }),
                    )],
                    Box::new(Reply::Silent),
                ),
                _ => Reply::Records(vec![json!({ "answer": "on time" })]),
            };
            let started = client.call("run.finish", json!({ "run_id": "hung" }), &mut handler);
            let report = started.await;
            let late = client.silent[0].clone();
            client
                .send(&json!({ "jsonrpc": "2.0", "id": late, "result": {} }))
                .await;
            report
        },
    );

    let file = run_file(&env, "hung");
    assert_eq!(
        (records(&file), work_items(&file)),
        (
            vec![(
                "pages".to_owned(),
                1,
                "1".to_owned(),
                json!({ "answer": "on time" })
            )],
            vec![("1".to_owned(), "succeeded".to_owned(), 2, None)],
        )
    );
}

/// With the settings' 60 s handler, a lease lasts 70 s of the paused clock:
/// when it ends, the engine cancels the attempt's request and asks again
/// under the next lease epoch. The cancelled attempt's answer that still
/// comes is a late commit, refused with `lease_lost`, its Records
/// discarded; the retried attempt's commit is the one that counts. The
/// `goodfetch::lease` trace the run fencing model describes is the same at
/// `batch`, the default, whose claims reach the run file in batches, and at
/// `full`, which writes each claim (#2174).
///
/// Covers: `story:3-40`, `story:3-41`, `error:lease_lost`, `setting:run_state.durability`
#[rstest::rstest]
fn a_late_commit_after_a_default_lease_ended_is_refused_and_the_retry_commits(
    #[values("batch", "full")] level: &str,
) {
    let env = TestEnv::new();

    let (arrivals, transitions) = crawl_fenced(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "late",
                        "seeds": seeds(1),
                        "settings": {
                            "run_state": { "durability": level },
                            "politeness": { "domain": { "delay": 0 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client.late = Some(vec![json!({ "answer": "late" })]);
            let mut handler = |params: &Value| match params["attempt"].as_u64() {
                Some(1) => Reply::Silent,
                _ => Reply::Records(vec![json!({ "answer": "on time" })]),
            };
            client
                .call("run.finish", json!({ "run_id": "late" }), &mut handler)
                .await;
            client.arrivals.clone()
        },
    );

    let (first, first_at) = &arrivals[0];
    let timeline: Vec<(String, Value, Duration)> = arrivals
        .iter()
        .map(|(message, at)| {
            (
                message["method"].as_str().unwrap().to_owned(),
                message["params"]["lease_epoch"]
                    .as_u64()
                    .map_or_else(|| message["params"]["id"].clone(), |epoch| json!(epoch)),
                at.duration_since(*first_at),
            )
        })
        .collect();
    assert_eq!(
        timeline,
        vec![
            ("crawl_request.handle".to_owned(), json!(1), Duration::ZERO),
            (
                "$/cancel".to_owned(),
                first["id"].clone(),
                Duration::from_secs(70)
            ),
            (
                "crawl_request.handle".to_owned(),
                json!(2),
                Duration::from_secs(70)
            ),
        ]
    );
    assert_eq!(
        (of_epoch(&transitions, 1), of_epoch(&transitions, 2)),
        (
            vec![
                "grant".to_owned(),
                "expire".to_owned(),
                "refuse_commit lease_lost".to_owned()
            ],
            vec![
                "grant".to_owned(),
                "commit".to_owned(),
                "release".to_owned()
            ],
        )
    );
    let file = run_file(&env, "late");
    assert_eq!(
        (records(&file), work_items(&file)),
        (
            vec![(
                "pages".to_owned(),
                1,
                "1".to_owned(),
                json!({ "answer": "on time" })
            )],
            vec![("1".to_owned(), "succeeded".to_owned(), 2, None)],
        )
    );
}

/// A handler that never answers any attempt fails its work item with
/// `handler_lost` once `crawl.retry.max`'s 2 retries are spent. The Error
/// code is the work item's, never a reply's, so the run file shows it.
///
/// Covers: `error:handler_lost`
#[test]
fn a_handler_that_never_answers_any_attempt_fails_its_work_item_with_handler_lost() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "gone", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call("run.finish", json!({ "run_id": "gone" }), &mut |_| {
                    Reply::Silent
                })
                .await
        },
    );

    let file = run_file(&env, "gone");
    assert_eq!(
        (records(&file), work_items(&file)),
        (
            Vec::new(),
            vec![(
                "1".to_owned(),
                "failed".to_owned(),
                3,
                Some("handler_lost".to_owned())
            )],
        )
    );
}

/// At each Durability level (ADR 0142), the file an abort leaves holds its
/// work items pending, as a resume reads them.
///
/// Covers: `operation:run.abort`, `setting:run_state.durability`
#[rstest::rstest]
fn an_aborted_crawl_stops_incomplete_and_its_work_items_return_to_pending(
    #[values("batch", "full", "fast", "periodic", "off")] level: &str,
) {
    let env = TestEnv::new();

    let report = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "aborted",
                        "seeds": seeds(2),
                        "settings": { "run_state": { "durability": level } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call("run.abort", json!({ "run_id": "aborted" }), &mut |_| {
                    Reply::Silent
                })
                .await
        },
    );

    let file = run_file(&env, "aborted");
    assert_eq!(
        (
            (
                &report["result"]["lifecycle"],
                &report["result"]["completeness"],
                &report["result"]["stop_reason"]
            ),
            work_items(&file),
        ),
        (
            (
                &json!("stopped"),
                &json!("incomplete"),
                &json!({ "kind": "abort", "by": "client" })
            ),
            vec![
                ("1".to_owned(), "pending".to_owned(), 0, None),
                ("2".to_owned(), "pending".to_owned(), 0, None),
            ],
        )
    );
}

/// ADR 0142's "Nothing removed" row of a crawl that writes nothing to its
/// run file until it stops: at `off` with no threshold, an answered page's
/// Records are not in the file while the crawl runs, and its clean stop
/// writes every one.
///
/// Covers: `setting:run_state.durability`, `setting:run_state.batch.pages`,
/// `setting:run_state.batch.interval`, `setting:run_state.batch.bytes`
#[test]
fn a_crawl_at_off_with_no_threshold_writes_its_records_only_as_it_stops() {
    let env = TestEnv::new();
    let mut while_running = None;

    let report = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "unwritten",
                        "seeds": seeds(2),
                        "settings": {
                            "crawl": { "handler": { "concurrency": 1 } },
                            "run_state": {
                                "durability": "off",
                                "batch": { "pages": "none", "interval": "none", "bytes": "none" },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                // One page at a time: the second's request comes once the
                // first's outcome was answered.
                if page_of(params).ends_with("/2") {
                    while_running = Some(records(&run_file(&env, "unwritten")).len());
                }
                answer_all(params)
            };
            client
                .call("run.finish", json!({ "run_id": "unwritten" }), &mut handler)
                .await
        },
    );

    assert_eq!(
        (
            while_running,
            &report["result"]["lifecycle"],
            records(&run_file(&env, "unwritten")).len(),
        ),
        (Some(0), &json!("finished"), 2)
    );
}

/// A start under the ID of a live crawl with other inputs raises
/// `run_conflict` listing each difference, and one with the same inputs
/// `run_in_use`, the crawl being live in this engine (ADR 0102).
///
/// Covers: `error:run_conflict`, `error:run_in_use`, `story:3-167`
#[test]
fn a_start_under_a_live_crawls_run_id_with_other_inputs_conflicts_and_one_with_the_same_is_in_use()
{
    let env = TestEnv::new();

    let answers = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut silent = |_: &Value| Reply::Silent;
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "same", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut silent,
                )
                .await;
            let other_seeds = client
                .call(
                    "crawl.start",
                    json!({ "run_id": "same", "seeds": seeds(2), "labels": { "page": {} } }),
                    &mut silent,
                )
                .await;
            let a_collie_run = client
                .call("run.start", json!({ "run_id": "same" }), &mut silent)
                .await;
            let same = client
                .call(
                    "crawl.start",
                    json!({ "run_id": "same", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut silent,
                )
                .await;
            (other_seeds, a_collie_run, same)
        },
    );

    assert_eq!(
        (
            (
                &answers.0["error"]["data"]["code"],
                &answers.0["error"]["data"]["differences"]
            ),
            (
                &answers.1["error"]["data"]["code"],
                &answers.1["error"]["data"]["differences"]
            ),
            &answers.2["error"]["data"]["code"],
        ),
        (
            (&json!("run_conflict"), &json!(["seeds"])),
            (&json!("run_conflict"), &json!(["product", "kind", "seeds"])),
            &json!("run_in_use"),
        )
    );
}

/// The Run index lists the crawl as Foxhound's, with its tags, and the
/// Run's own state records the Product it needs (ADR 0098).
///
/// Covers: `story:3-28`
#[test]
fn a_crawl_needs_foxhound_in_its_run_state_and_its_run_index_row() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "tagged", "tags": ["nightly", "shop"], "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |_: &Value| Reply::Records(Vec::new());
            client
                .call("run.finish", json!({ "run_id": "tagged" }), &mut handler)
                .await
        },
    );

    let index = Connection::open(env.home().join("1").join("run-index.sqlite")).unwrap();
    let row: (String, String, String, String, String) = index
        .query_row(
            "SELECT location, kind, needs, tags, lifecycle FROM runs WHERE run_id = 'tagged'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let needs: String = run_file(&env, "tagged")
        .query_row("SELECT needs FROM run", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        (row, needs),
        (
            (
                "runs/tagged".to_owned(),
                "crawl".to_owned(),
                "foxhound".to_owned(),
                r#"["nightly","shop"]"#.to_owned(),
                "finished".to_owned(),
            ),
            "foxhound".to_owned(),
        )
    );
}

/// A crawl's own settings, the run layer, shape its attempts.
///
/// Covers: `story:3-86`, `setting:crawl.retry.max`
#[test]
fn a_crawls_settings_shape_its_attempts() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "once",
                        "seeds": seeds(1),
                        "settings": { "crawl": { "retry": { "max": 0 } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |_: &Value| Reply::Fails("retry_requested", true);
            client
                .call("run.finish", json!({ "run_id": "once" }), &mut handler)
                .await
        },
    );

    assert_eq!(
        work_items(&run_file(&env, "once")),
        vec![(
            "1".to_owned(),
            "failed".to_owned(),
            1,
            Some("retry_requested".to_owned())
        )]
    );
}

/// An Operator policy's cap tightened through the engine's own write
/// (`config.policy_write`) while a crawl goes on reaches the running crawl at
/// its next admission point through the engine's settings snapshot, reading no
/// configuration file per admission (ADRs 0031 and 0140): the crawl going stops
/// retrying under the tightened cap, and a crawl started after also runs under
/// it.
///
/// Covers: `story:3-88`, `story:12-98`, `setting:crawl.retry.max`, `setting:crawl.handler.concurrency`, `setting:crawl.retry.handler_failed`, `setting:timeout.handler`
#[test]
fn an_operator_policy_cap_tightened_during_a_crawl_reaches_the_running_crawl() {
    use goodfetch_counted_work::Row;

    let env = TestEnv::new();
    let started =
        |run_id: &str| json!({ "run_id": run_id, "seeds": seeds(1), "labels": { "page": {} } });

    goodfetch_test_support::runtime().block_on(async {
        let dependencies = default_dependencies(&env, RunStateOptions::default());
        let (network, dialer) = transport::in_memory();
        let metrics = goodfetch_engine::metrics::Metrics::none();
        let work = metrics.counted_work().clone();
        let engine = engine().with_metrics(metrics);
        let client = async {
            let mut client = Client::dialed(&dialer).await;
            let hello = client
                .call(
                    "hello",
                    json!({
                        "protocol_version": "0.1",
                        "surface": "cli",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(hello["result"]["product"], "foxhound");

            // First: a multi-seed crawl with no policy writes counts zero
            // configuration reads across all admissions after `crawl.start`.
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "steady", "seeds": seeds(5), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let reads_before_admissions = work.read(Row::ConfigurationReads);
            client
                .call("run.finish", json!({ "run_id": "steady" }), &mut |_| {
                    Reply::Records(Vec::new())
                })
                .await;
            assert_eq!(
                work.read(Row::ConfigurationReads),
                reads_before_admissions,
                "admissions read no configuration file"
            );

            // Second: start `"going"`, then tighten `crawl.retry.max` to 0 via
            // `config.policy_write` during its first attempt.
            let read = client
                .call("config.policy_read", json!({}), &mut |_| Reply::Silent)
                .await;
            let digest = read["result"]["digest"].clone();
            client
                .call("crawl.start", started("going"), &mut |_| Reply::Silent)
                .await;
            let mut tighten = tighten_retry_cap_on_first_attempt(digest);
            client
                .call("run.finish", json!({ "run_id": "going" }), &mut tighten)
                .await;
            assert_eq!(
                client.replies.len(),
                1,
                "config.policy_write reply expected"
            );
            assert!(
                client.replies[0].get("result").is_some(),
                "{}",
                client.replies[0]
            );

            client
                .call("crawl.start", started("after"), &mut |_| Reply::Silent)
                .await;
            client
                .call("run.finish", json!({ "run_id": "after" }), &mut |_| {
                    Reply::Fails("retry_requested", true)
                })
                .await;
            client.close().await;
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client
        );
        served.unwrap();
    });

    let failed = vec![(
        "1".to_owned(),
        "failed".to_owned(),
        1,
        Some("retry_requested".to_owned()),
    )];
    assert_eq!(
        (
            work_items(&run_file(&env, "going")),
            work_items(&run_file(&env, "after"))
        ),
        (failed.clone(), failed)
    );
}

fn tighten_retry_cap_on_first_attempt(digest: Value) -> impl FnMut(&Value) -> Reply {
    let mut tightened = false;
    move |_: &Value| {
        if tightened {
            return Reply::Fails("retry_requested", true);
        }
        tightened = true;
        let write = json!({
            "digest": digest,
            "changes": [{ "table": "cap", "key": "crawl.retry.max", "value": 0 }],
        });
        Reply::Calls(
            vec![("config.policy_write", write)],
            Box::new(Reply::Fails("retry_requested", true)),
        )
    }
}

/// An Operator policy's cap loosened while a crawl goes on does not reach
/// it: the crawl keeps the value the cap it began under held it to, and its
/// Run report names the version of the policy it began under, while a crawl
/// started after the change takes the loosened cap (ADR 0031).
///
/// Covers: `story:12-98`, `setting:crawl.retry.max`
#[test]
fn an_operator_policy_loosened_cap_applies_to_a_new_crawl_only() {
    let env = TestEnv::new();
    let policy = env.home().join("1").join("operator-policy.toml");
    let tight = "version = \"0.1\"\n\n[cap.crawl.retry]\nmax = 1\n";
    std::fs::create_dir_all(policy.parent().unwrap()).unwrap();
    std::fs::write(&policy, tight).unwrap();
    let started =
        |run_id: &str| json!({ "run_id": run_id, "seeds": seeds(1), "labels": { "page": {} } });

    let (going, after) = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call("crawl.start", started("going"), &mut |_| Reply::Silent)
                .await;
            let mut loosen = |_: &Value| {
                std::fs::write(&policy, "version = \"0.1\"\n\n[cap.crawl.retry]\nmax = 5\n")
                    .unwrap();
                Reply::Fails("retry_requested", true)
            };
            let going = client
                .call("run.finish", json!({ "run_id": "going" }), &mut loosen)
                .await;
            client
                .call("crawl.start", started("after"), &mut |_| Reply::Silent)
                .await;
            let mut fails = |_: &Value| Reply::Fails("retry_requested", true);
            let after = client
                .call("run.finish", json!({ "run_id": "after" }), &mut fails)
                .await;
            (going, after)
        },
    );

    let attempts = |run_id: &str| work_items(&run_file(&env, run_id))[0].2;
    assert_eq!(
        (
            attempts("going"),
            going["result"]["policy_version"].clone(),
            attempts("after"),
            after["result"]["policy_version"] == going["result"]["policy_version"],
        ),
        (2, json!("sha256:0ee1c4517f01bd0e"), 3, false)
    );
}

/// A crawl whose `fetch.tier` forces a tier this engine does not build,
/// for the Run or for one of its Labels, is refused before its Run begins,
/// naming the setting and the tier (spec #579), and a Label setting a key
/// a Label does not take is refused with `setting_not_applicable`, as is
/// the Run's own `timeout.run`, which only the Connection sets (ADR 0083);
/// the conformance fetch suite starts one under `http`.
///
/// Covers: `story:5-128`, `story:5-118`, `setting:fetch.tier`
#[rstest::rstest]
/// The light-browser tier is built, but only a Run that switches
/// `fetch.light_browser` on takes it (ADR 0020).
///
/// Covers: `error:capability_unavailable`, `setting:fetch.light_browser`, `story:5-120`
#[case::light_browser_the_run_does_not_allow(
    json!({ "fetch": { "tier": "light_browser" } }),
    json!({}),
    json!(["capability_unavailable", "fetch.light_browser", "light_browser"])
)]
/// Covers: `error:capability_unavailable`, `setting:fetch.light_browser`
#[case::light_browser_by_a_label(
    json!({}),
    json!({ "list": { "settings": { "fetch": { "tier": "light_browser" } } } }),
    json!(["capability_unavailable", "fetch.light_browser", "light_browser"])
)]
/// Covers: `error:setting_not_applicable`
#[case::a_key_a_label_does_not_take(
    json!({}),
    json!({ "list": { "settings": { "crawl": { "max_depth": 2 } } } }),
    json!(["setting_not_applicable", "crawl.max_depth", null])
)]
/// Covers: `story:11-70`, `setting:timeout.run`, `error:setting_not_applicable`
#[case::a_run_timeout_of_the_runs_own(
    json!({ "timeout": { "run": 60_000 } }),
    json!({}),
    json!(["setting_not_applicable", "timeout.run", null])
)]
fn a_crawl_forcing_a_fetch_tier_not_built_is_refused_with_capability_unavailable(
    #[case] settings: Value,
    #[case] labels: Value,
    #[case] expected: Value,
) {
    let env = TestEnv::new();

    let forced = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "forced",
                        "seeds": seeds(1),
                        "labels": labels,
                        "settings": settings,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    let refusal = &forced["error"]["data"];
    assert_eq!(
        (
            json!([refusal["code"], refusal["key"], refusal["kind"]]),
            &refusal["layer"]
        ),
        (expected, &json!("run")),
        "{forced}"
    );
}

/// `fetch.tier_race` switched on while a domain admits one request at a
/// time, where its navigation could never start beside its browser-fetch,
/// is refused before its Run begins with `setting_not_applicable` naming
/// the key and the Run's layer (ADR 0086), as is `fetch.tier_race` on a
/// Label, which the Run alone sets; a `fetch.encoding` that is no WHATWG
/// Encoding label, and a `crawl.content_types` of the Run or a Label that
/// is no list of media ranges (ADR 0119), are refused with
/// `setting_invalid`.
#[rstest::rstest]
/// Covers: `story:6-263`, `setting:fetch.tier_race`, `error:setting_not_applicable`
#[case::a_race_one_request_at_a_time(
    json!({ "fetch": { "tier_race": true }, "politeness": { "domain": { "concurrency": 1 } } }),
    json!({}),
    json!(["setting_not_applicable", "fetch.tier_race", null])
)]
/// Covers: `error:setting_not_applicable`
#[case::a_race_for_a_label(
    json!({}),
    json!({ "list": { "settings": { "fetch": { "tier_race": true } } } }),
    json!(["setting_not_applicable", "fetch.tier_race", null])
)]
/// Covers: `setting:fetch.encoding`, `error:setting_invalid`
#[case::an_unknown_encoding_for_the_run(
    json!({ "fetch": { "encoding": "klingon" } }),
    json!({}),
    json!(["setting_invalid", "fetch.encoding", null])
)]
/// Covers: `story:6-264`, `setting:crawl.content_types`, `error:setting_invalid`
#[case::content_types_that_are_no_media_ranges_for_the_run(
    json!({ "crawl": { "content_types": ["*/html"] } }),
    json!({}),
    json!(["setting_invalid", "crawl.content_types", null])
)]
/// Covers: `story:6-264`, `setting:crawl.content_types`, `error:setting_invalid`
#[case::content_types_that_are_no_media_ranges_for_a_label(
    json!({}),
    json!({ "pdf": { "settings": { "crawl": { "content_types": ["pdf"] } } } }),
    json!(["setting_invalid", "crawl.content_types", null])
)]
fn a_crawl_setting_a_fetch_key_it_cannot_apply_is_refused_before_it_begins(
    #[case] settings: Value,
    #[case] labels: Value,
    #[case] expected: Value,
) {
    a_crawl_forcing_a_fetch_tier_not_built_is_refused_with_capability_unavailable(
        settings, labels, expected,
    );
}

/// A setting that can never serve is refused, not ignored (ADRs 0110 and
/// 0120): a Label keeping responses (`fetch.kept_responses.urls`) on a
/// forced `http` or `browser_fetch` tier, its own or the Run's, and one
/// keeping its URLs' fragments (`crawl.keep_url_fragment`, its own or the
/// Run's) on a forced document tier, fail the start with
/// `setting_not_applicable` naming the key before the Run begins, ahead of
/// the tier's own `capability_unavailable`; responses kept on a tier that
/// could serve them are refused with `capability_unavailable` until the
/// engine keeps them.
///
/// Covers: `story:6-262`
#[rstest::rstest]
/// Covers: `setting:fetch.kept_responses.urls`, `error:setting_not_applicable`
#[case::responses_kept_on_a_labels_forced_http(
    json!({}),
    json!({ "api": { "settings": { "fetch": { "tier": "http", "kept_responses": { "urls": ["**/api/*"] } } } } }),
    json!(["setting_not_applicable", "fetch.kept_responses.urls", null])
)]
/// Covers: `setting:fetch.kept_responses.urls`, `error:setting_not_applicable`
#[case::responses_kept_on_a_labels_forced_browser_fetch(
    json!({}),
    json!({ "api": { "settings": { "fetch": { "tier": "browser_fetch", "kept_responses": { "urls": ["**/api/*"] } } } } }),
    json!(["setting_not_applicable", "fetch.kept_responses.urls", null])
)]
/// Covers: `setting:fetch.kept_responses.urls`, `error:setting_not_applicable`
#[case::responses_kept_by_a_label_on_the_runs_forced_http(
    json!({ "fetch": { "tier": "http" } }),
    json!({ "api": { "settings": { "fetch": { "kept_responses": { "urls": ["**/api/*"] } } } } }),
    json!(["setting_not_applicable", "fetch.kept_responses.urls", null])
)]
/// Covers: `story:6-221`, `setting:crawl.keep_url_fragment`, `error:setting_not_applicable`
#[case::fragments_kept_on_a_labels_forced_http(
    json!({}),
    json!({ "app": { "settings": { "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "http" } } } }),
    json!(["setting_not_applicable", "crawl.keep_url_fragment", null])
)]
/// Covers: `story:6-221`, `setting:crawl.keep_url_fragment`, `error:setting_not_applicable`
#[case::fragments_kept_on_a_labels_forced_discovered_api(
    json!({}),
    json!({ "app": { "settings": { "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "discovered_api" } } } }),
    json!(["setting_not_applicable", "crawl.keep_url_fragment", null])
)]
/// Covers: `story:6-221`, `setting:crawl.keep_url_fragment`, `error:setting_not_applicable`
#[case::fragments_kept_by_the_run_on_a_labels_forced_browser_fetch(
    json!({ "crawl": { "keep_url_fragment": true } }),
    json!({ "app": { "settings": { "fetch": { "tier": "browser_fetch" } } } }),
    json!(["setting_not_applicable", "crawl.keep_url_fragment", null])
)]
/// Covers: `story:6-221`, `setting:crawl.keep_url_fragment`, `error:setting_not_applicable`
#[case::fragments_kept_by_the_run_on_its_forced_http(
    json!({ "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "http" } }),
    json!({}),
    json!(["setting_not_applicable", "crawl.keep_url_fragment", null])
)]
fn a_label_whose_settings_can_never_be_served_is_refused_at_the_runs_start(
    #[case] settings: Value,
    #[case] labels: Value,
    #[case] expected: Value,
) {
    a_crawl_forcing_a_fetch_tier_not_built_is_refused_with_capability_unavailable(
        settings, labels, expected,
    );
}

/// `fetch.kept_responses.urls` accepts globs and regex matchers alongside
/// `fetch.kept_responses.max_size` on the browser tier, and rejects an
/// unsupported regex at `crawl.start` with `pattern_unsupported` (ADR 0110).
///
/// Covers: `story:5-141`, `setting:fetch.kept_responses.urls`, `setting:fetch.kept_responses.max_size`
#[test]
fn a_label_keeping_responses_on_the_browser_starts_and_rejects_unsupported_patterns() {
    let env = TestEnv::new();
    let engine = engine();
    let (refused, _) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "seeds": [{ "url": "https://shop.test/", "label": "api" }],
                        "labels": {
                            "api": {
                                "settings": {
                                    "fetch": {
                                        "tier": "browser",
                                        "kept_responses": {
                                            "urls": [{ "kind": "regex", "pattern": "a(?=b)" }],
                                            "max_size": 1024
                                        }
                                    }
                                }
                            }
                        }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );
    let error = refused["error"].clone();
    assert_eq!(
        error["data"]["code"],
        json!("pattern_unsupported"),
        "{refused}"
    );
}

/// A crawl's start checks a field's selector on the engine's Counted work,
/// the one its Run compiles the selector through: a start refused for a
/// later field compiled the CSS selector there once (#2605) and parsed the
/// refused `XPath` expression there once (#2713), where a Run reading them
/// would find them kept, rather than on Counted work of the check's own.
#[test]
fn a_start_checks_a_fields_selector_on_the_engines_counted_work() {
    let env = TestEnv::new();
    let metrics = goodfetch_engine::metrics::Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine().with_metrics(metrics);

    let (refused, _) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "refused",
                        "seeds": seeds(1),
                        "datasets": [],
                        "extraction": {
                            "formats": { "markdown": true },
                            "fields": {
                                "lead": { "locator": { "kind": "css", "selector": "p.lead" } },
                                "unread": { "locator": { "kind": "xpath", "selector": "count(//h1)" } },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(
        (
            &refused["error"]["data"]["code"],
            work.read(goodfetch_counted_work::Row::PageSelectorCompilations)
        ),
        (&json!("invalid_params"), 2),
        "{refused}"
    );
}

/// A Saved identity's Session source, which gives the Sessions that open
/// from it a login.
fn shop() -> Value {
    json!({ "kind": "saved_identity", "name": "shop" })
}

fn shop_pool() -> Value {
    json!([
        { "kind": "saved_identity", "name": "shop-a" },
        { "kind": "saved_identity", "name": "shop-b" },
    ])
}

/// A pool whose Sessions hold a login, from a `session.source` (#2418) or
/// `session.pool.sources` (#1081),
/// never sends from a Session's own transport, so an explicit
/// `fetch.http_from: transport` where its Sessions open, the Run's for the
/// Run's pool and a Label's own for its requests, conflicts with the
/// identity `session.source` fixed: the start is refused with
/// `setting_locked`, whose `limit` names `session.source`, its value and
/// the layer that set it, and `settings` as its origin: the Run's
/// `settings` or the Label's, a scope's `settings` option (ADRs 0083 and
/// 0093).
///
/// Covers: `setting:fetch.http_from`, `setting:session.source`, `setting:session.pool.sources`, `error:setting_locked`
#[rstest::rstest]
#[case::a_labels_own_login_pool(
    json!({}),
    json!({ "account": { "settings": { "session": { "source": shop() }, "fetch": { "http_from": "transport" } } } }),
    json!({ "key": "session.source", "value": shop(), "layer": "run", "origin": "settings" })
)]
#[case::a_labels_own_pool_sources(
    json!({}),
    json!({ "account": { "settings": { "session": { "pool": { "sources": shop_pool() } }, "fetch": { "http_from": "transport" } } } }),
    json!({ "key": "session.pool.sources", "value": shop_pool(), "layer": "run", "origin": "settings" })
)]
#[case::the_runs_login_pool(
    json!({ "session": { "source": shop() }, "fetch": { "http_from": "transport" } }),
    json!({}),
    json!({ "key": "session.source", "value": shop(), "layer": "run", "origin": "settings" })
)]
#[case::the_runs_pool_sources(
    json!({ "session": { "pool": { "sources": shop_pool() } }, "fetch": { "http_from": "transport" } }),
    json!({}),
    json!({ "key": "session.pool.sources", "value": shop_pool(), "layer": "run", "origin": "settings" })
)]
#[case::a_label_on_the_runs_login_pool(
    json!({ "session": { "source": shop() } }),
    json!({ "list": { "settings": { "fetch": { "http_from": "transport" } } } }),
    json!({ "key": "session.source", "value": shop(), "layer": "run", "origin": "settings" })
)]
fn transport_on_a_pool_that_holds_a_login_is_refused_at_the_runs_start(
    #[case] settings: Value,
    #[case] labels: Value,
    #[case] limit: Value,
) {
    let env = TestEnv::new();

    let refused = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "login",
                        "seeds": seeds(1),
                        "labels": labels,
                        "settings": settings,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    let refusal = &refused["error"]["data"];
    assert_eq!(
        (
            json!([refusal["code"], refusal["key"], refusal["layer"]]),
            &refusal["limit"],
        ),
        (json!(["setting_locked", "fetch.http_from", "run"]), &limit),
        "{refused}"
    );
}

/// An inherited `fetch.http_from` yields to a pool's login (ADR 0083): a
/// Label whose own pool holds one under the Run's `transport`, and a
/// login pool under `learned`, start, their requests sent from the
/// browser (#2418).
///
/// Covers: `setting:fetch.http_from`, `setting:session.source`
#[rstest::rstest]
#[case::a_labels_login_pool_under_the_runs_transport(
    json!({ "fetch": { "http_from": "transport" } }),
    json!({ "account": { "settings": { "session": { "source": shop() } } }, "page": {} })
)]
#[case::the_runs_login_pool_under_learned(
    json!({ "session": { "source": shop() }, "fetch": { "http_from": "learned" } }),
    json!({ "page": {} })
)]
#[case::a_labels_login_pool_under_its_own_learned(
    json!({}),
    json!({ "account": { "settings": { "session": { "source": shop() }, "fetch": { "http_from": "learned" } } }, "page": {} })
)]
fn a_login_pool_under_a_value_that_yields_starts(#[case] settings: Value, #[case] labels: Value) {
    let env = TestEnv::new();

    let started = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "login",
                        "seeds": seeds(1),
                        "labels": labels,
                        "settings": settings,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(started["result"]["run_id"], "login", "{started}");
}

/// Forcing `fetch.tier: "light_browser"` on any scope (the Run or a declared
/// Label) whose Session pool holds a login or Saved identity (`session.source`,
/// `session.pool.sources`, or a Label's `login` step, including inheritance
/// via `secrets.*` or inheriting a Run-level forced `light_browser` tier) is
/// refused at `crawl.start` with `setting_not_applicable` naming `fetch.tier`
/// (ADRs 0020, 0035 and 0056; #1194).
///
/// Covers: `story:8-236`, `setting:fetch.tier`, `setting:fetch.light_browser`, `setting:session.source`, `setting:session.pool.sources`, `error:setting_not_applicable`
#[rstest::rstest]
#[case::run_saved_identity(
    json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "session": { "source": shop() },
    }),
    json!({ "page": {} })
)]
#[case::run_pool_sources(
    json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "session": { "pool": { "sources": shop_pool() } },
    }),
    json!({ "page": {} })
)]
#[case::label_forces_light_on_run_saved_identity(
    json!({
        "fetch": { "tier": "auto", "light_browser": true },
        "session": { "source": shop() },
    }),
    json!({
        "account": { "settings": { "fetch": { "tier": "light_browser" } } },
        "page": {},
    })
)]
#[case::label_with_secrets_inherits_run_saved_identity_and_forces_light(
    json!({
        "fetch": { "tier": "auto", "light_browser": true },
        "session": { "source": shop() },
    }),
    json!({
        "secret_lbl": {
            "settings": {
                "fetch": { "tier": "light_browser" },
                "secrets": {
                    "placeholders": {
                        "tok": { "reference": "env:TOK", "domains": ["shop.test"] }
                    }
                }
            }
        },
        "page": {},
    })
)]
#[case::label_own_saved_identity_forces_light(
    json!({ "fetch": { "tier": "auto", "light_browser": true } }),
    json!({
        "account": {
            "settings": {
                "session": { "source": shop() },
                "fetch": { "tier": "light_browser" },
            }
        },
        "page": {},
    })
)]
#[case::label_own_saved_identity_inherits_run_forced_light(
    json!({ "fetch": { "tier": "light_browser", "light_browser": true } }),
    json!({
        "account": { "settings": { "session": { "source": shop() } } },
        "page": {},
    })
)]
#[case::label_own_pool_sources_forces_light(
    json!({ "fetch": { "tier": "auto", "light_browser": true } }),
    json!({
        "account": {
            "settings": {
                "session": { "pool": { "sources": shop_pool() } },
                "fetch": { "tier": "light_browser" },
            }
        },
        "page": {},
    })
)]
fn forcing_light_browser_on_a_login_or_saved_identity_pool_is_refused_at_start(
    #[case] settings: Value,
    #[case] labels: Value,
) {
    let env = TestEnv::new();

    let refused = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "light-login",
                        "seeds": seeds(1),
                        "labels": labels,
                        "settings": settings,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    let data = &refused["error"]["data"];
    assert_eq!(
        (&data["code"], &data["key"], &data["layer"]),
        (
            &json!("setting_not_applicable"),
            &json!("fetch.tier"),
            &json!("run")
        ),
        "expected setting_not_applicable on fetch.tier: {refused}"
    );
}

/// Allowing `fetch.light_browser: true` under `fetch.tier: "auto"` on a Run
/// with a direct-egress Saved identity starts cleanly (login pools skip
/// `light_sampled` at runtime while non-login Labels may still use Lightpanda),
/// and a Label that explicitly clears `session.source: null` or overrides
/// `fetch.tier: "browser"` is not refused (ADRs 0020, 0035 and 0056; #1194).
///
/// Covers: `story:8-236`, `setting:fetch.tier`, `setting:fetch.light_browser`, `setting:session.source`
#[rstest::rstest]
#[case::run_saved_identity_under_auto_with_light_browser_enabled(
    json!({
        "fetch": { "tier": "auto", "light_browser": true },
        "session": { "source": shop() },
    }),
    json!({ "page": {} }),
    false
)]
#[case::run_forced_light_when_login_label_overrides_to_browser(
    json!({ "fetch": { "tier": "light_browser", "light_browser": true } }),
    json!({
        "account": {
            "settings": {
                "session": { "source": shop() },
                "fetch": { "tier": "browser" },
            }
        },
        "page": {},
    }),
    true
)]
#[case::public_label_clearing_run_saved_identity_may_force_light(
    json!({
        "fetch": { "tier": "auto", "light_browser": true },
        "session": { "source": shop() },
    }),
    json!({
        "public": {
            "settings": {
                "session": { "source": null },
                "fetch": { "tier": "light_browser" },
            }
        },
        "page": {},
    }),
    true
)]
fn light_browser_starts_when_login_pools_are_not_forced_onto_it(
    #[case] settings: Value,
    #[case] labels: Value,
    #[case] forces_light_on_non_login: bool,
) {
    let has_light_browser_build = goodfetch_engine::browser_cache::Platform::current()
        .build_platform()
        .is_some_and(|platform| {
            goodfetch_fetch_tier::light_browser_pins()
                .iter()
                .any(|pin| pin.platform == Some(platform))
        });
    if forces_light_on_non_login && !has_light_browser_build {
        return;
    }
    let env = TestEnv::new();

    let started = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "light-login-ok",
                        "seeds": seeds(1),
                        "labels": labels,
                        "settings": settings,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(started["result"]["run_id"], "light-login-ok", "{started}");
}

/// A Label keeping its URLs' fragments on a tier that runs the page's
/// scripts, forced or chosen by the engine, starts, as does a Label
/// dropping them on a forced `http` tier (ADR 0120).
///
/// Covers: `story:6-221`, `setting:crawl.keep_url_fragment`
#[rstest::rstest]
#[case::on_a_forced_browser(json!({ "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "browser" } }))]
#[case::under_auto(json!({ "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "auto" } }))]
#[case::dropped_on_a_forced_http(json!({ "crawl": { "keep_url_fragment": false }, "fetch": { "tier": "http" } }))]
fn a_label_keeping_fragments_on_a_tier_that_serves_them_starts(#[case] label: Value) {
    let env = TestEnv::new();

    let started = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "fragments",
                        "seeds": seeds(1),
                        "labels": { "app": { "settings": label }, "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(started["result"]["run_id"], "fragments", "{started}");
}

/// A crawl request's identity follows `crawl.keep_url_fragment`, which is
/// fixed for a Run's life (ADRs 0102 and 0120): a start under the Run's ID
/// that changes it, for the Run or for a Label, is refused with
/// `setting_not_applicable` naming the key, while one that keeps it passes
/// that check to find the Run live in this engine, `run_in_use`.
///
/// Covers: `story:6-221`, `setting:crawl.keep_url_fragment`, `error:setting_not_applicable`
#[test]
fn a_start_under_a_runs_id_that_changes_keep_url_fragment_is_refused() {
    let env = TestEnv::new();
    let start = |settings: Value, labels: Value| {
        json!({
            "run_id": "fixed",
            "seeds": seeds(1),
            "labels": labels,
            "settings": settings,
        })
    };
    let keeping = json!({ "app": { "settings": { "crawl": { "keep_url_fragment": true }, "fetch": { "tier": "browser" } } }, "page": {} });
    let dropping = json!({ "app": { "settings": { "fetch": { "tier": "browser" } } }, "page": {} });

    let answers = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut answers = Vec::new();
            for params in [
                start(json!({}), keeping.clone()),
                start(json!({}), dropping.clone()),
                start(
                    json!({ "crawl": { "keep_url_fragment": true } }),
                    keeping.clone(),
                ),
                start(json!({}), keeping.clone()),
            ] {
                answers.push(
                    client
                        .call("crawl.start", params, &mut |_| Reply::Silent)
                        .await,
                );
            }
            answers
        },
    );

    let read: Vec<Value> = answers
        .iter()
        .map(|answer| {
            answer.get("error").map_or_else(
                || answer["result"]["run_id"].clone(),
                |error| json!([error["data"]["code"], error["data"]["key"]]),
            )
        })
        .collect();
    assert_eq!(
        read,
        vec![
            json!("fixed"),
            json!(["setting_not_applicable", "crawl.keep_url_fragment"]),
            json!(["setting_not_applicable", "crawl.keep_url_fragment"]),
            json!(["run_in_use", null]),
        ]
    );
}

/// A crawl whose `fetch.redirect.max` is outside 1 to 19, as many
/// redirects as the browser follows, is refused before its Run begins
/// (ADR 0118): following none is `crawl.handle_statuses`'s to say.
///
/// Covers: `story:5-124`, `setting:fetch.redirect.max`, `error:setting_invalid`
#[rstest::rstest]
#[case::none(0)]
#[case::one_past_the_browsers(20)]
fn a_crawl_whose_redirect_count_the_browser_cannot_keep_is_refused(#[case] max: u64) {
    let env = TestEnv::new();

    let refused = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "redirects",
                        "seeds": seeds(1),
                        "settings": { "fetch": { "redirect": { "max": max } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    let refusal = &refused["error"]["data"];
    assert_eq!(
        (&refusal["code"], &refusal["key"], &refusal["layer"]),
        (
            &json!("setting_invalid"),
            &json!("fetch.redirect.max"),
            &json!("run")
        ),
        "{refused}"
    );
}

/// `datasets.<name>.retention` configured on a crawl Run is parsed through the
/// settings resolver and wired through `CrawlRun::started` so expired Records
/// of that Dataset are pruned on the paused clock while other Datasets stay;
/// setting `datasets` on a Label is refused with `setting_not_applicable`
/// naming `datasets` (ADR 0016; ticket 694).
///
async fn dataset_record_count(client: &mut Client, run_id: &str, dataset: &str) -> usize {
    let page = client
        .call(
            "dataset.page",
            json!({ "run_id": run_id, "dataset": dataset }),
            &mut |_| Reply::Silent,
        )
        .await;
    page["result"]["records"]
        .as_array()
        .map_or(usize::MAX, Vec::len)
}

fn retention_seed_reply(params: &Value, second_url: &str) -> Reply {
    let req_id = params["crawl_request"]["id"].clone();
    let lease = params["lease_epoch"].clone();
    if params["crawl_request"]["url"] == json!(second_url) {
        return Reply::After(
            Duration::from_secs(16),
            Box::new(Reply::Records(Vec::new())),
        );
    }
    Reply::Calls(
        vec![
            (
                "crawl_request.push",
                json!({
                    "run_id": "retention-wired",
                    "crawl_request_id": req_id,
                    "lease_epoch": lease,
                    "dataset": "contacts",
                    "records": [{ "email": "old@example.test" }],
                }),
            ),
            (
                "crawl_request.push",
                json!({
                    "run_id": "retention-wired",
                    "crawl_request_id": req_id,
                    "lease_epoch": lease,
                    "dataset": "archive",
                    "records": [{ "email": "keep@example.test" }],
                }),
            ),
            (
                "crawl_request.enqueue",
                json!({
                    "run_id": "retention-wired",
                    "crawl_request_id": req_id,
                    "lease_epoch": lease,
                    "url": second_url,
                    "label": "page",
                }),
            ),
        ],
        Box::new(Reply::Records(Vec::new())),
    )
}

/// Covers: `story:4-120`, `setting:datasets`, `error:setting_not_applicable`
#[test]
fn dataset_retention_wired_through_crawl_run_started_prunes_expired_records_and_refuses_label_scope()
 {
    let env = TestEnv::new();

    let (label_refusal, remaining_contacts, remaining_archive) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let label_refusal = client
                .call(
                    "crawl.start",
                    json!({
                        "labels": {
                            "page": {
                                "settings": {
                                    "datasets": { "contacts": { "retention": 10_000 } },
                                }
                            }
                        },
                        "run_id": "retention-on-label",
                        "seeds": seeds(1),
                        "datasets": [{ "name": "contacts" }],
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "retention-wired",
                        "seeds": seeds(1),
                        "datasets": [{ "name": "contacts" }, { "name": "archive" }],
                        "settings": {
                            "crawl": { "keep_alive": true },
                            "timeout": { "handler": 30_000 },
                            "datasets": { "contacts": { "retention": 10_000 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(
                started["result"]["run_id"],
                json!("retention-wired"),
                "{started}"
            );

            let second_url = seeds(2)[1]["url"].as_str().unwrap().to_owned();
            let handled = client
                .call(
                    "run.finish",
                    json!({ "run_id": "retention-wired" }),
                    &mut |params| retention_seed_reply(params, &second_url),
                )
                .await;
            assert_eq!(
                handled["result"]["lifecycle"],
                json!("finished"),
                "{handled}"
            );

            let contacts = dataset_record_count(client, "retention-wired", "contacts").await;
            let archive = dataset_record_count(client, "retention-wired", "archive").await;
            (label_refusal, contacts, archive)
        },
    );

    let refusal = &label_refusal["error"]["data"];
    assert_eq!(
        (&refusal["code"], &refusal["key"]),
        (
            &json!("setting_not_applicable"),
            &json!("datasets.contacts.retention")
        ),
        "{label_refusal}"
    );
    assert_eq!((remaining_contacts, remaining_archive), (0, 1));
}

#[test]
fn map_handoff_state_error_maps_closed_state_to_run_not_found() {
    let run_id = goodfetch_protocol::run::RunId::parse("crawl-p0").unwrap();
    let mapped = super::map_handoff_state_error(
        &run_id,
        "install domain handoff",
        &crate::run_state::StateError::Closed,
    );
    assert_eq!(mapped.code(), goodfetch_protocol::run::RUN_NOT_FOUND.name);
}

#[test]
fn map_handoff_state_error_maps_closed_run_file_to_run_not_found() {
    let run_id = goodfetch_protocol::run::RunId::parse("crawl-p0").unwrap();
    let mapped = super::map_handoff_state_error(
        &run_id,
        "install domain handoff",
        &crate::run_state::StateError::RunFile(goodfetch_engine::run_state::RunStateError::Closed),
    );
    assert_eq!(mapped.code(), goodfetch_protocol::run::RUN_NOT_FOUND.name);
}

#[test]
fn map_handoff_state_error_maps_sqlite_error_to_internal_error() {
    let run_id = goodfetch_protocol::run::RunId::parse("crawl-p0").unwrap();
    let mapped = super::map_handoff_state_error(
        &run_id,
        "install domain handoff",
        &crate::run_state::StateError::RunFile(
            goodfetch_engine::run_state::RunStateError::Sqlite {
                path: PathBuf::from("run.sqlite"),
                message: "disk I/O error".to_owned(),
            },
        ),
    );
    assert_eq!(
        mapped.code(),
        goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError.name()
    );
}
