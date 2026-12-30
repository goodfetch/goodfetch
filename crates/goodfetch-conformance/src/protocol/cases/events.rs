//! The page suite's page events and bodies cases (ADRs 0081, 0085 and 0118,
//! ticket #703), on the Proving ground's page events page, which writes to
//! its console, requests a body, a missing page, a path a route may abort,
//! a page on another site and a host that does not resolve, opens a
//! WebSocket and throws an exception it does not catch: `page.on` listens
//! to each event of the page, which the listening call itself carries
//! under its credits, never the engine's shared event stream, and a
//! listener whose call is cancelled no longer fires; a
//! blocked, an aborted and a failed request each fail as Playwright reports
//! them; a body `page.wait_for_request_finished` kept reads whole, a
//! dropped one raises `body_unavailable` and a cut one `response_truncated`,
//! and a read of a response that never ends `deadline_exceeded` at its
//! `timeout`.

use std::collections::BTreeMap;

use goodfetch_protocol::connection::{CALL_CANCELLED, CANCEL, DEADLINE_EXCEEDED};
use goodfetch_protocol::download::{DOWNLOAD_SAVE_AS, RUN_DOWNLOADS};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::events::{CREDIT, EVENTS, EVENTS_SUBSCRIBE};
use goodfetch_protocol::page::events as page_events;
use goodfetch_protocol::page::events::{
    BODY_UNAVAILABLE, PAGE_ON, PAGE_WAIT_FOR_REQUEST_FINISHED, RESPONSE_BODY,
};
use goodfetch_protocol::page::files::PAGE_FILE_CHOOSER;
use goodfetch_protocol::page::route::{PAGE_ROUTE, ROUTE_ABORT, ROUTE_HANDLE};
use goodfetch_protocol::page::waits::PAGE_WAIT_FOR_RESPONSE;
use goodfetch_protocol::page::{
    CHUNK, LOCATOR_CLICK, PAGE_DOWNLOAD, PAGE_GOTO, PAGE_RELOAD, RESPONSE_TRUNCATED,
};
use goodfetch_protocol::run::{RUN_AXES_CHANGED, RUN_FINISH};
use goodfetch_protocol::settings::TIMEOUT_WAIT;
use serde_json::{Map, Value, json};

use super::navigation::url_on;
use super::{Checks, Site, finish_run, host_of, new_page, start_run};
use crate::protocol::connection::{Connection, Gone};
use crate::protocol::target::BROWSER_DEADLINE;

/// A case of these lines, by its ID in the page suite's case list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    NetworkAndLoadEvents,
    ConsoleAndPageErrors,
    FailedRequests,
    Credits,
    OnlyItsCall,
    DownloadAndFileChooser,
    Bodies,
    BodyTimeout,
}

impl Case {
    /// The case `id` names, if it is one of these lines.
    pub(super) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "a-pages-network-and-load-events-carry-their-data-and-a-cancelled-listener-no-longer-fires" => {
                Self::NetworkAndLoadEvents
            }
            "console-messages-and-uncaught-exceptions-carry-their-data-from-when-a-listener-is-armed" => {
                Self::ConsoleAndPageErrors
            }
            "a-blocked-an-aborted-and-a-failed-request-each-fail-as-playwright-reports-them" => {
                Self::FailedRequests
            }
            "a-slow-listener-holds-its-page-events-and-reads-one-per-credit" => Self::Credits,
            "a-pages-events-go-only-to-the-call-that-listens-never-the-event-stream" => {
                Self::OnlyItsCall
            }
            "download-and-file-chooser-events-deliver-their-handles-and-save-as-writes-whole" => {
                Self::DownloadAndFileChooser
            }
            "a-kept-body-reads-whole-a-dropped-one-is-unavailable-and-a-cut-one-is-truncated" => {
                Self::Bodies
            }
            "a-body-read-of-a-response-that-never-ends-raises-deadline-exceeded-at-its-timeout" => {
                Self::BodyTimeout
            }
            _ => return None,
        })
    }

    /// Runs the case on the open Connection against `site`.
    pub(super) fn run(
        self,
        connection: &mut Connection,
        site: &Site,
        checks: &mut Checks,
    ) -> Result<(), Gone> {
        match self {
            Self::NetworkAndLoadEvents => network_and_load(connection, site, checks),
            Self::ConsoleAndPageErrors => console_and_page_errors(connection, site, checks),
            Self::FailedRequests => failed_requests(connection, site, checks),
            Self::Credits => credits(connection, site, checks),
            Self::OnlyItsCall => only_its_call(connection, site, checks),
            Self::DownloadAndFileChooser => download_and_file_chooser(connection, site, checks),
            Self::Bodies => bodies(connection, site, checks),
            Self::BodyTimeout => body_timeout(connection, site, checks),
        }
    }
}

/// The credits a listening call grants at once, more than a case's events.
const CREDITS: u32 = 10_000;

/// The Connection as these cases read it: the events the case's own
/// listening calls delivered so far, never another case's, those of the
/// case's subscription to the shared event stream apart, the answers read
/// while waiting for another, as a Client matches each answer to its call
/// by ID, and every `route.handle` request answered by aborting the
/// request, as a handler calling `route.abort()` does.
struct Exchange<'connection> {
    connection: &'connection mut Connection,
    events: Vec<Value>,
    /// The events of the case's subscription to the shared event stream.
    streamed: Vec<Value>,
    /// The answers read before their call was waited for, by its ID.
    answers: BTreeMap<i64, Value>,
    /// The case's listening calls.
    listeners: Vec<i64>,
    /// The case's subscription's call, if it has one.
    subscription: Option<i64>,
}

impl<'connection> Exchange<'connection> {
    fn new(connection: &'connection mut Connection) -> Self {
        Self {
            connection,
            events: Vec::new(),
            streamed: Vec::new(),
            answers: BTreeMap::new(),
            listeners: Vec::new(),
            subscription: None,
        }
    }

    /// Takes in one message: a batch's events, a route's request, an
    /// answer, kept for [`answer`](Self::answer), or else the message.
    fn read(&mut self) -> Result<Option<Value>, Gone> {
        let message = self.connection.next_within(BROWSER_DEADLINE)?;
        if message["method"] == json!(ROUTE_HANDLE.name) {
            let route_id = message["params"]["route_id"].clone();
            self.connection
                .request(ROUTE_ABORT.name, &json!({ "route_id": route_id }))?;
            self.connection.reply(&message["id"], &json!({}))?;
            return Ok(None);
        }
        if message["method"] == json!(EVENTS) {
            let events = message["params"]["events"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let id = &message["params"]["id"];
            if self.subscription.is_some_and(|ours| *id == json!(ours)) {
                self.streamed.extend(events);
            } else if self.listeners.iter().any(|ours| *id == json!(ours)) {
                self.events.extend(events);
            }
            return Ok(None);
        }
        if message.get("method").is_none()
            && let Some(id) = message["id"].as_i64()
        {
            self.answers.insert(id, message);
            return Ok(None);
        }
        Ok(Some(message))
    }

    /// The answer to the request `id`.
    fn answer(&mut self, id: i64) -> Result<Value, Gone> {
        loop {
            if let Some(answer) = self.answers.remove(&id) {
                return Ok(answer);
            }
            self.read()?;
        }
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<i64, Gone> {
        self.connection.request(method, params)
    }

    fn call(&mut self, method: &str, params: &Value) -> Result<Value, Gone> {
        let id = self.connection.request(method, params)?;
        self.answer(id)
    }

    /// Sends a cancellation notification for the in-flight call `id` and
    /// returns its answer.
    fn cancel(&mut self, id: i64) -> Result<Value, Gone> {
        self.connection.notify(CANCEL, &json!({ "id": id }))?;
        self.answer(id)
    }

    /// Grants `credits` to the listening call `id`.
    fn grant_credits(&mut self, id: i64, credits: u32) -> Result<(), Gone> {
        self.connection
            .notify(CREDIT, &json!({ "id": id, "credits": credits }))
    }

    /// Grants one credit to `listener`, reads until new events arrive, and
    /// returns how many events arrived in that batch.
    fn receive_one_credit(&mut self, listener: i64) -> Result<usize, Gone> {
        self.grant_credits(listener, 1)?;
        let before = self.events.len();
        while self.events.len() == before {
            self.read()?;
        }
        Ok(self.events.len() - before)
    }

    /// Whether no listening-call events have arrived yet.
    fn no_events_yet(&self) -> bool {
        self.events.is_empty()
    }

    /// Clears the events recorded from listening calls so far.
    fn clear_events(&mut self) {
        self.events.clear();
    }

    /// The 1-based positions of the listening-call events read so far.
    fn event_positions(&self) -> Vec<u64> {
        self.events
            .iter()
            .filter_map(|event| event["position"].as_u64())
            .collect()
    }

    /// Reads until an event `name` whose data `holds` arrived.
    fn until(&mut self, name: &str, holds: impl Fn(&Value) -> bool) -> Result<(), Gone> {
        while !self
            .events
            .iter()
            .any(|event| event["event"] == json!(name) && holds(&event["data"]))
        {
            self.read()?;
        }
        Ok(())
    }

    /// Reads until an event on the shared stream satisfies `holds`.
    fn until_streamed(&mut self, holds: impl Fn(&Value) -> bool) -> Result<(), Gone> {
        while !self.streamed.iter().any(&holds) {
            self.read()?;
        }
        Ok(())
    }

    /// Whether any event received on the shared stream satisfies `holds`.
    fn streamed_any(&self, holds: impl Fn(&Value) -> bool) -> bool {
        self.streamed.iter().any(holds)
    }

    /// The data of every event `name` read so far.
    fn data(&self, name: &str) -> Vec<Value> {
        self.events
            .iter()
            .filter(|event| event["event"] == json!(name))
            .map(|event| event["data"].clone())
            .collect()
    }

    /// Subscribes to the shared event stream, granting it every credit.
    fn subscribe(&mut self) -> Result<i64, Gone> {
        let id = self.connection.request(EVENTS_SUBSCRIBE.name, &json!({}))?;
        self.subscription = Some(id);
        self.connection
            .notify(CREDIT, &json!({ "id": id, "credits": CREDITS }))?;
        Ok(id)
    }

    /// Cancels the case's shared-stream subscription and reads its end.
    fn unsubscribe(&mut self) -> Result<(), Gone> {
        if let Some(id) = self.subscription.take() {
            self.connection.notify(CANCEL, &json!({ "id": id }))?;
            self.answer(id)?;
        }
        Ok(())
    }

    /// Cancels the case's subscription and finishes its Run `run_id`, whose
    /// pages' listeners then answer.
    fn end(mut self, run_id: &str) -> Result<(), Gone> {
        self.unsubscribe()?;
        finish_run(self.connection, run_id)
    }

    /// Listens to `event` of `page`, granting the listening call `credits`
    /// at once, and answers its id.
    fn listen_with(&mut self, page: &Value, event: &str, credits: u32) -> Result<i64, Gone> {
        let id = self
            .connection
            .request(PAGE_ON.name, &json!({ "page_id": page, "event": event }))?;
        self.listeners.push(id);
        if credits > 0 {
            self.connection
                .notify(CREDIT, &json!({ "id": id, "credits": credits }))?;
        }
        Ok(id)
    }

    /// Listens to `event` of `page` with credits for every event.
    fn listen(&mut self, page: &Value, event: &str) -> Result<i64, Gone> {
        self.listen_with(page, event, CREDITS)
    }
}

/// Starts the Run `run_id` with `settings` and opens a page on it, when the
/// Proving ground serves the page events page.
fn opened(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    settings: &Value,
    checks: &mut Checks,
) -> Result<Option<(Value, String)>, Gone> {
    let url = url_on(site, "access/1", "/page-events");
    checks.check(
        "the Proving ground serves the page events page",
        url.is_some(),
    );
    let Some(url) = url else {
        return Ok(None);
    };
    start_run(connection, site, run_id, settings, checks)?;
    Ok(new_page(connection, run_id, checks)?.map(|page| (json!(page.page_id), url)))
}

/// Whether `request` names its headers in lowercase, its `user-agent`
/// among them.
fn lowercase_headers(request: &Value) -> bool {
    request["headers"].as_object().is_some_and(|headers| {
        headers.contains_key("user-agent")
            && headers
                .keys()
                .all(|name| *name == name.to_ascii_lowercase())
    })
}

fn url_of(data: &Value) -> &str {
    data["url"].as_str().unwrap_or_default()
}

/// Whether the page's one WebSocket was reported with the frame the page
/// sent and at least one it received.
fn web_socket_reported(exchange: &Exchange<'_>, page: &Value) -> bool {
    let sockets = exchange.data(page_events::PAGE_WEB_SOCKET.name);
    sockets.len() == 1
        && exchange.data("web_socket.frame_sent")
            == vec![json!({
                "page_id": page,
                "web_socket_id": sockets[0]["web_socket_id"],
                "payload": "page-events hello",
                "binary": false,
            })]
        && !exchange.data("web_socket.frame_received").is_empty()
}

/// Every network event and `load` and `domcontentloaded` carry ADR 0085's
/// data, and a listener whose call is cancelled no longer fires.
fn network_and_load(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-page-events";
    let Some((page, url)) = opened(connection, site, run_id, &json!({}), checks)? else {
        return Ok(());
    };
    let mut exchange = Exchange::new(connection);
    let mut request_listener = 0;
    for event in [
        "request",
        "request_finished",
        "request_failed",
        "response",
        "web_socket",
        "load",
        "dom_content_loaded",
    ] {
        let id = exchange.listen(&page, event)?;
        if event == "request" {
            request_listener = id;
        }
    }
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": url }))?;
    exchange.until("web_socket.close", |_| true)?;
    let requests = exchange.data(page_events::PAGE_REQUEST.name);
    let document = requests.iter().find(|request| url_of(request) == url);
    checks.check(
        "the document's request is a navigation request of the page, a `GET` of a `document`",
        document.is_some_and(|request| {
            request["page_id"] == page
                && request["method"] == json!("GET")
                && request["resource_type"] == json!("document")
                && request["is_navigation_request"] == json!(true)
        }),
    );
    checks.check(
        "the document's request names its headers in lowercase, as Playwright gives them",
        document.is_some_and(lowercase_headers),
    );
    checks.check(
        "the body's request is a `fetch` that no redirect led to",
        requests.iter().any(|request| {
            url_of(request).ends_with("/page-events/data.json")
                && request["resource_type"] == json!("fetch")
                && request["redirect_chain"] == json!([])
        }),
    );
    let responses = exchange.data(page_events::PAGE_RESPONSE.name);
    let status = |suffix: &str| {
        responses
            .iter()
            .find(|exchange| url_of(&exchange["response"]).ends_with(suffix))
            .map(|exchange| exchange["response"]["status"].clone())
    };
    checks.check(
        "the responses carry their status: the document 200, the body 200, the missing page 404",
        (
            status("/page-events"),
            status("/page-events/data.json"),
            status("/page-events/missing"),
        ) == (Some(json!(200)), Some(json!(200)), Some(json!(404))),
    );
    checks.check(
        "no response says a service worker supplied it",
        responses
            .iter()
            .all(|exchange| exchange["response"]["from_service_worker"] == json!(false)),
    );
    checks.check(
        "the body's request finished",
        exchange
            .data(page_events::PAGE_REQUEST_FINISHED.name)
            .iter()
            .any(|request| url_of(request).ends_with("/page-events/data.json")),
    );
    checks.check(
        "the request to a host that does not resolve failed with `net::ERR_NAME_NOT_RESOLVED`",
        exchange
            .data(page_events::PAGE_REQUEST_FAILED.name)
            .iter()
            .any(|request| {
                url_of(request).contains("nowhere.invalid")
                    && request["failure"]["error_text"] == json!("net::ERR_NAME_NOT_RESOLVED")
            }),
    );
    checks.check(
        "the page's WebSocket is reported with its URL, its sent frame and a received one",
        web_socket_reported(&exchange, &page),
    );
    checks.check(
        "the document fired `domcontentloaded` and `load`",
        exchange.data(page_events::PAGE_DOM_CONTENT_LOADED.name)
            == vec![json!({ "page_id": page })]
            && exchange.data(page_events::PAGE_LOAD.name) == vec![json!({ "page_id": page })],
    );
    no_longer_fires(&mut exchange, &page, &url, request_listener, checks)?;
    exchange.end(run_id)
}

/// Cancelling the `request` listener's call `listener` removes it: the
/// page's next requests are no `page.request` events, its responses still
/// are.
fn no_longer_fires(
    exchange: &mut Exchange<'_>,
    page: &Value,
    url: &str,
    listener: i64,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let cancelled = exchange.cancel(listener)?;
    checks.check(
        "cancelling a listener's call ends it with `call_cancelled`",
        cancelled["error"]["data"]["code"] == CALL_CANCELLED.name,
    );
    exchange.clear_events();
    exchange.call(PAGE_RELOAD.name, &json!({ "page_id": page }))?;
    exchange.until(page_events::PAGE_RESPONSE.name, |exchange| {
        url_of(&exchange["response"]) == url
    })?;
    checks.check(
        "a reload's requests are no `page.request` events once its listener is gone, its responses still are",
        exchange.data(page_events::PAGE_REQUEST.name).is_empty(),
    );
    Ok(())
}

/// Console messages carry their type, text and location, an uncaught
/// exception its name, message and stack, and a listener gets none of what
/// the page wrote before it was armed.
fn console_and_page_errors(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-page-console";
    let Some((page, url)) = opened(connection, site, run_id, &json!({}), checks)? else {
        return Ok(());
    };
    let mut exchange = Exchange::new(connection);
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": url }))?;
    exchange.listen(&page, "console")?;
    exchange.listen(&page, "page_error")?;
    exchange.call(PAGE_RELOAD.name, &json!({ "page_id": page }))?;
    exchange.until(page_events::PAGE_CONSOLE.name, |message| {
        message["text"] == json!("page-events error")
    })?;
    exchange.until(page_events::PAGE_PAGE_ERROR.name, |_| true)?;
    let messages = exchange.data(page_events::PAGE_CONSOLE.name);
    checks.check(
        "the reload's three messages arrive with their type and text, none from before the listener",
        messages
            .iter()
            .map(|message| (message["type"].clone(), message["text"].clone()))
            .collect::<Vec<_>>()
            == vec![
                (json!("log"), json!("page-events 1 true")),
                (json!("warning"), json!("page-events warning")),
                (json!("error"), json!("page-events error")),
            ],
    );
    checks.check(
        "each names the page and its location in the page's document",
        messages.iter().all(|message| {
            message["page_id"] == page
                && message["location"]["url"] == json!(url)
                && message["location"]["line_number"]
                    .as_u64()
                    .is_some_and(|line| line > 0)
        }),
    );
    let errors = exchange.data(page_events::PAGE_PAGE_ERROR.name);
    checks.check(
        "the uncaught exception is a `TypeError` with its message and stack",
        errors.first().is_some_and(|error| {
            error["page_id"] == page
                && error["name"] == json!("TypeError")
                && error["message"] == json!("page-events uncaught")
                && error["stack"]
                    .as_str()
                    .is_some_and(|stack| stack.starts_with("TypeError: page-events uncaught\n"))
        }),
    );
    exchange.end(run_id)
}

/// A request the domain policy blocked, one a route aborted and one whose
/// host does not resolve each fail as Playwright reports them, the blocked
/// one with its Error code.
fn failed_requests(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-page-failures";
    let host = url_on(site, "access/1", "/")
        .as_deref()
        .and_then(host_of)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let settings = json!({ "egress": { "allowed_domains": [host, "nowhere.invalid"] } });
    let Some((page, url)) = opened(connection, site, run_id, &settings, checks)? else {
        return Ok(());
    };
    let mut exchange = Exchange::new(connection);
    exchange.listen(&page, "request_failed")?;
    exchange.request(
        PAGE_ROUTE.name,
        &json!({ "page_id": page, "url": { "kind": "glob", "pattern": "**/page-events/aborted" } }),
    )?;
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": url }))?;
    exchange.until(page_events::PAGE_REQUEST_FAILED.name, |request| {
        url_of(request).contains("nowhere.invalid")
    })?;
    let failed = exchange.data(page_events::PAGE_REQUEST_FAILED.name);
    let failure = |part: &str| {
        failed
            .iter()
            .find(|request| url_of(request).contains(part))
            .map(|request| request["failure"].clone())
            .unwrap_or_default()
    };
    let blocked = failure("elsewhere.test");
    checks.check(
        "the request the domain policy blocked fails with `net::ERR_BLOCKED_BY_CLIENT` and `egress_refused`",
        blocked["error_text"] == json!("net::ERR_BLOCKED_BY_CLIENT")
            && blocked["error"]["code"] == EGRESS_REFUSED.name,
    );
    checks.check(
        "the request a route aborted fails with `net::ERR_FAILED`",
        failure("/page-events/aborted") == json!({ "error_text": "net::ERR_FAILED" }),
    );
    checks.check(
        "the request to a host that does not resolve fails with `net::ERR_NAME_NOT_RESOLVED`",
        failure("nowhere.invalid") == json!({ "error_text": "net::ERR_NAME_NOT_RESOLVED" }),
    );
    exchange.end(run_id)
}

/// A listener whose call grants no credits holds its events: the page
/// loads and they wait; each credit then sends one, in position order, the
/// positions the call's own from 1.
fn credits(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-page-credits";
    let Some((page, url)) = opened(connection, site, run_id, &json!({}), checks)? else {
        return Ok(());
    };
    let mut exchange = Exchange::new(connection);
    let listener = exchange.listen_with(&page, "request", 0)?;
    let went = exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": url }))?;
    checks.check(
        "the page loads while its events wait",
        went["result"]["response"]["status"] == json!(200) && exchange.no_events_yet(),
    );
    let mut batches = Vec::new();
    for _ in 0..2 {
        batches.push(exchange.receive_one_credit(listener)?);
    }
    checks.check("each credit sends one event", batches == [1, 1]);
    exchange.grant_credits(listener, CREDITS)?;
    exchange.until(page_events::PAGE_REQUEST.name, |request| {
        url_of(request).contains("nowhere.invalid")
    })?;
    let positions = exchange.event_positions();
    checks.check(
        "the events arrive in the order of their positions, the call's own from 1, the document's request first",
        positions.first() == Some(&1)
            && positions.windows(2).all(|pair| pair[0] + 1 == pair[1])
            && exchange
                .data(page_events::PAGE_REQUEST.name)
                .first()
                .is_some_and(|request| url_of(request) == url),
    );
    exchange.end(run_id)
}

/// A page's events go to the `page.on` call that listens to them alone:
/// a subscription to the engine's shared event stream on the same
/// Connection, which another Client's would be too, gets none of them,
/// while it gets the Run's own events.
fn only_its_call(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-page-only-its-call";
    let Some((page, url)) = opened(connection, site, run_id, &json!({}), checks)? else {
        return Ok(());
    };
    let mut exchange = Exchange::new(connection);
    exchange.subscribe()?;
    exchange.listen(&page, "request")?;
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": url }))?;
    exchange.until(page_events::PAGE_REQUEST.name, |request| {
        url_of(request).contains("nowhere.invalid")
    })?;
    checks.check(
        "the listening call carries the page's requests",
        exchange
            .data(page_events::PAGE_REQUEST.name)
            .iter()
            .any(|request| url_of(request) == url),
    );
    // Through the exchange, which keeps the stream's events read meanwhile.
    exchange.call(RUN_FINISH.name, &json!({ "run_id": run_id }))?;
    exchange.until_streamed(|event| {
        event["event"] == json!(RUN_AXES_CHANGED.name)
            && event["data"]["lifecycle"] == json!("finished")
    })?;
    checks.check(
        "the shared event stream carries the Run's end and none of the page's events",
        !exchange.streamed_any(|event| {
            event["event"]
                .as_str()
                .is_some_and(|name| name.starts_with("page.") || name.starts_with("web_socket."))
        }),
    );
    exchange.unsubscribe()
}

/// A body `page.wait_for_request_finished` kept reads whole after the page
/// navigated away; another is read on demand while the browser holds it,
/// then raises `body_unavailable` naming the waiter; a cut one raises
/// `response_truncated`.
fn bodies(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-page-bodies";
    let cut = site.named_url("fetch-edge.test", "/cut/content-length");
    let Some(other) = site.catalog_url().map(ToOwned::to_owned) else {
        checks.check("the Proving ground serves the case's pages", false);
        return Ok(());
    };
    let Some((page, url)) = opened(connection, site, run_id, &json!({}), checks)? else {
        return Ok(());
    };
    let mut exchange = Exchange::new(connection);
    let waiting = exchange.request(
        PAGE_WAIT_FOR_REQUEST_FINISHED.name,
        &json!({ "page_id": page, "url": { "kind": "glob", "pattern": "**/page-events/data.json" } }),
    )?;
    let went = exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": url }))?;
    let finished = exchange.answer(waiting)?;
    checks.check(
        format!(
            "`{}` armed before the navigation answers the body's request and its 200",
            PAGE_WAIT_FOR_REQUEST_FINISHED.name
        ),
        url_of(&finished["result"]["request"]).ends_with("/page-events/data.json")
            && finished["result"]["response"]["status"] == json!(200),
    );
    let body = |exchange: &mut Exchange<'_>, request_id: &Value| {
        exchange.call(
            RESPONSE_BODY.name,
            &json!({ "page_id": page, "request_id": request_id }),
        )
    };
    let document_id = went["result"]["response"]["request_id"].clone();
    let document = body(&mut exchange, &document_id)?;
    checks.check(
        "the document's body reads on demand while the browser holds it",
        handle_bytes(&document).is_some_and(|bytes| {
            String::from_utf8_lossy(&bytes).contains("<title>page-events</title>")
        }),
    );
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": other }))?;
    let kept = body(&mut exchange, &finished["result"]["request"]["request_id"])?;
    checks.check(
        "the kept body reads whole once the page navigated away",
        handle_bytes(&kept)
            .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok())
            .is_some_and(|json| json["page_events"].is_string()),
    );
    let dropped = body(&mut exchange, &document_id)?;
    let data = &dropped["error"]["data"];
    checks.check(
        format!(
            "the document's body the browser dropped raises `{}` naming its URL",
            BODY_UNAVAILABLE.name
        ),
        data["code"] == json!(BODY_UNAVAILABLE.name) && data["url"] == json!(url),
    );
    checks.check(
        format!("its fix names `{}`", PAGE_WAIT_FOR_REQUEST_FINISHED.name),
        data["fix"]
            .as_str()
            .is_some_and(|fix| fix.contains(PAGE_WAIT_FOR_REQUEST_FINISHED.name)),
    );
    let cut_went = exchange.call(
        PAGE_GOTO.name,
        &json!({ "page_id": page, "url": cut, "wait_until": "commit" }),
    )?;
    let cut_body = body(&mut exchange, &cut_went["result"]["response"]["request_id"])?;
    checks.check(
        format!(
            "a body cut mid-transfer raises `{}` naming its URL, never read as whole",
            RESPONSE_TRUNCATED.name
        ),
        cut_body["error"]["data"]["code"] == json!(RESPONSE_TRUNCATED.name)
            && cut_body["error"]["data"]["url"] == json!(cut),
    );
    exchange.end(run_id)
}

/// How long the body read of [`body_timeout`] waits, in milliseconds.
const BODY_TIMEOUT: u64 = 500;

/// A body read waits for its request to end only within its `timeout`
/// (ADR 0080): on the live board's server-sent events stream, whose
/// response never ends, it raises `deadline_exceeded` naming
/// `timeout.wait` at the call's own value, at the run layer.
fn body_timeout(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-page-body-timeout";
    let board = site.start_url("live/1").map(str::to_owned);
    checks.check(
        "the Proving ground serves the task `live/1`",
        board.is_some(),
    );
    let Some(board) = board else {
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;
    let Some(page) = new_page(connection, run_id, checks)? else {
        return Ok(());
    };
    let page = json!(page.page_id);
    let mut exchange = Exchange::new(connection);
    let streaming = exchange.request(
        PAGE_WAIT_FOR_RESPONSE.name,
        &json!({ "page_id": page, "url": { "kind": "glob", "pattern": "**/events" } }),
    )?;
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": board }))?;
    let stream = exchange.answer(streaming)?;
    let read = exchange.call(
        RESPONSE_BODY.name,
        &json!({
            "page_id": page,
            "request_id": stream["result"]["request"]["request_id"],
            "timeout": BODY_TIMEOUT,
        }),
    )?;
    let data = &read["error"]["data"];
    checks.check(
        format!(
            "a body read of the event stream, which never ends, raises `{}` past its `timeout`",
            DEADLINE_EXCEEDED.name
        ),
        data["code"] == json!(DEADLINE_EXCEEDED.name),
    );
    checks.check(
        format!(
            "its limit is `{}` at the call's own value, at the run layer",
            TIMEOUT_WAIT.name
        ),
        data["limit"] == json!({ "key": TIMEOUT_WAIT.name, "value": BODY_TIMEOUT, "layer": "run", "origin": "argument" }),
    );
    exchange.end(run_id)
}

/// `page.on` delivers `download` (with a Run-scoped `download_id` that
/// `run.downloads` recovers and `download.save_as` writes whole) and
/// `file_chooser` (with `file_chooser_id` and `is_multiple`), and cancelling
/// each listener ends with `call_cancelled` (A05-09; ADRs 0085 and 0116).
fn download_and_file_chooser(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-page-events-files";
    let dl_url = site.start_url("files/3").map(str::to_owned);
    let upload_url = site.start_url("actionability/35").map(str::to_owned);
    checks.check(
        "the Proving ground serves `files/3` and `actionability/35`",
        dl_url.is_some() && upload_url.is_some(),
    );
    let (Some(dl_url), Some(upload_url)) = (dl_url, upload_url) else {
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;
    let Some(page) = new_page(connection, run_id, checks)? else {
        return finish_run(connection, run_id);
    };
    let page = json!(page.page_id);
    let mut exchange = Exchange::new(connection);

    check_download_event(&mut exchange, run_id, &page, &dl_url, checks)?;
    check_file_chooser_event(&mut exchange, &page, &upload_url, checks)?;
    exchange.end(run_id)
}

fn check_download_event(
    exchange: &mut Exchange<'_>,
    run_id: &str,
    page: &Value,
    dl_url: &str,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let dl_listener = exchange.listen(page, "download")?;
    exchange.call(PAGE_GOTO.name, &json!({ "page_id": page, "url": dl_url }))?;
    exchange.call(
        LOCATOR_CLICK.name,
        &json!({ "locator": { "page_id": page, "selector": "a[download]" } }),
    )?;
    exchange.until(PAGE_DOWNLOAD.name, |_| true)?;
    let download_ev = exchange
        .data(PAGE_DOWNLOAD.name)
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    let download_id = download_ev["download_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    checks.check(
        "`page.on(\"download\")` emits `page.download` with page, Run-scoped ID, URL and name",
        download_ev["page_id"] == *page
            && download_id.starts_with(&format!("{run_id}.download-"))
            && url_of(&download_ev).ends_with("/files/export.csv")
            && download_ev["suggested_filename"]
                .as_str()
                .is_some_and(|name| name.ends_with("-export.csv")),
    );

    // Stream via `download.save_as` (works identically on Attached, Daemon, and Browser host).
    let save_id = exchange.request(
        DOWNLOAD_SAVE_AS.name,
        &json!({ "download_id": download_id }),
    )?;
    exchange.grant_credits(save_id, 64)?;
    let mut saved_bytes = Vec::new();
    let saved = loop {
        if let Some(answer) = exchange.answers.remove(&save_id) {
            break answer;
        }
        if let Some(msg) = exchange.read()?
            && msg["method"] == json!(CHUNK)
            && msg["params"]["id"] == json!(save_id)
        {
            if let Some(b64) = msg["params"]["data"].as_str()
                && let Ok(decoded) = data_encoding::BASE64.decode(b64.as_bytes())
            {
                saved_bytes.extend_from_slice(&decoded);
            }
            exchange.grant_credits(save_id, 1)?;
        }
    };
    let listed = exchange.call(RUN_DOWNLOADS.name, &json!({ "run_id": run_id }))?;
    let entry = listed["result"]["downloads"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["download_id"] == json!(download_id)));
    checks.check(
        "`download.save_as` delivers whole bytes matching `run.downloads` size and SHA-256",
        saved["result"]["written"] == json!(false)
            && saved["result"]["size"].as_u64()
                == Some(u64::try_from(saved_bytes.len()).unwrap_or(0))
            && saved_bytes.starts_with(b"id,word\n")
            && entry.is_some_and(|row| {
                row["state"] == json!("complete")
                    && row["size"] == saved["result"]["size"]
                    && row["sha256"] == saved["result"]["sha256"]
            }),
    );
    let dl_cancelled = exchange.cancel(dl_listener)?;
    checks.check(
        "cancelling `download` listener ends with `call_cancelled`",
        dl_cancelled["error"]["data"]["code"] == json!(CALL_CANCELLED.name),
    );
    Ok(())
}

fn check_file_chooser_event(
    exchange: &mut Exchange<'_>,
    page: &Value,
    upload_url: &str,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let fc_listener = exchange.listen(page, "file_chooser")?;
    exchange.call(
        PAGE_GOTO.name,
        &json!({ "page_id": page, "url": upload_url }),
    )?;
    let click_id = exchange.request(
        LOCATOR_CLICK.name,
        &json!({ "locator": { "page_id": page, "selector": "#upload-file" } }),
    )?;
    exchange.until(PAGE_FILE_CHOOSER.name, |_| true)?;
    let clicked = exchange.answer(click_id)?;
    let chooser = exchange
        .data(PAGE_FILE_CHOOSER.name)
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    checks.check(
        "`page.on(\"file_chooser\")` emits `page.file_chooser` with handle ID and multiplicity",
        clicked.get("result").is_some()
            && chooser["page_id"] == *page
            && chooser["file_chooser_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && chooser["is_multiple"] == json!(false),
    );
    let fc_cancelled = exchange.cancel(fc_listener)?;
    checks.check(
        "cancelling `file_chooser` listener ends with `call_cancelled`",
        fc_cancelled["error"]["data"]["code"] == json!(CALL_CANCELLED.name),
    );
    Ok(())
}

/// The bytes of the page body file a `response.body` answer's handle names,
/// read on the same machine as the engine.
#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous harness reads a body's file on its own thread, outside any async worker"
)]
fn handle_bytes(answer: &Value) -> Option<Vec<u8>> {
    std::fs::read(answer["result"]["path"].as_str()?).ok()
}
