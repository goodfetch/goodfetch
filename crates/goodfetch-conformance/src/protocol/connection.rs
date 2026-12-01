//! The harness's side of one Connection: requests numbered from 1, the
//! answer to each read past the notifications that come meanwhile, and every
//! message exchanged recorded as a case's evidence, `{"from": "client" |
//! "engine", "message": …}`, or `"raw"` for a line that is no JSON, as the
//! Scripted engine records them (ADR 0069), a Daemon's token redacted. On a
//! process Plugin's Connection, the harness stands for the engine, so the
//! sides are `"engine"` and `"plugin"`.

use std::fmt;
use std::time::Duration;

use goodfetch_protocol::catalog::{ErrorGroup, Product};
use goodfetch_protocol::connection::{HELLO, HelloParams, ProductVersion, Surface};
use goodfetch_protocol::jsonrpc::{
    ErrorData, ErrorObject, ErrorResponse, Notification, Request, RequestId, Response, Version,
};
use goodfetch_protocol::page::{PAGE_GOTO, PageOpened};
use goodfetch_protocol::result_document::{CaseCheck, Evidence, OracleAnswer};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::target::{
    BROWSER_DEADLINE, DEADLINE, EngineTarget, Next, START_DEADLINE, StartError, Started,
};

/// What a kept message holds in place of the Daemon's token: the evidence
/// lands in a result document a Release cell uploads, whose secret scan
/// refuses the token (ADR 0067).
const REDACTED: &str = "[redacted]";

/// `message` with each string that holds `token` holding [`REDACTED`] there.
fn redacted(message: &Value, token: &str) -> Value {
    if token.is_empty() {
        return message.clone();
    }
    match message {
        Value::String(text) if text.contains(token) => Value::String(text.replace(token, REDACTED)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| redacted(item, token)).collect())
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), redacted(value, token)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Why the Connection gave no more answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Gone {
    /// The target closed it.
    Closed,
    /// Nothing came within this many seconds.
    Silent(u64),
    /// Writing or reading failed.
    Failed(String),
}

impl fmt::Display for Gone {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => formatter.write_str("the target closed the Connection"),
            Self::Silent(seconds) => {
                write!(formatter, "the target answered nothing within {seconds} s")
            }
            Self::Failed(reason) => write!(formatter, "the Connection failed: {reason}"),
        }
    }
}

/// The Error code a failure answer names; `null` for a result.
pub(crate) fn code_of(answer: &Value) -> &Value {
    &answer["error"]["data"]["code"]
}

/// Whether `answer` is a navigation's document response with `status`.
pub(crate) fn responded_with(answer: &Value, status: u16) -> bool {
    answer["result"]["response"]["status"] == json!(status)
}

/// An answer, and what came before it that answered something else.
pub(crate) struct Answer {
    /// The response carrying the request's ID.
    pub(crate) message: Value,
    /// Every other message read while waiting for it.
    pub(crate) others: Vec<Value>,
}

/// One open Connection.
pub(crate) struct Connection {
    started: Started,
    next_id: i64,
    exchanged: Vec<Value>,
    /// What `hello` exchanged, saved once the opening finishes.
    opening: Vec<Value>,
    /// Whether its `hello` named a surface that acts for a model.
    for_model: bool,
    /// The IDs a reply could not carry back since the suite last took them.
    unanswered: Vec<Value>,
    /// How the evidence names the harness's side and the target's.
    sides: Sides,
}

/// How a Connection's evidence names the side that sent each message.
#[derive(Clone, Copy)]
struct Sides {
    harness: &'static str,
    target: &'static str,
}

impl Connection {
    pub(crate) fn new(started: Started) -> Self {
        Self {
            started,
            next_id: 1,
            exchanged: Vec::new(),
            opening: Vec::new(),
            for_model: false,
            unanswered: Vec::new(),
            sides: Sides {
                harness: "client",
                target: "engine",
            },
        }
    }

    /// The Connection to a process Plugin, for which the harness stands as
    /// the engine.
    pub(crate) fn to_plugin(started: Started) -> Self {
        Self {
            sides: Sides {
                harness: "engine",
                target: "plugin",
            },
            ..Self::new(started)
        }
    }

    /// Sends `hello`, announcing `product` from `surface`, records whether
    /// this Connection acts for a model, and returns the target's answer.
    pub(crate) fn send_hello(&mut self, product: Product, surface: Surface) -> Result<Value, Gone> {
        let params = HelloParams {
            needs: Some(product),
            ..self.hello_params(surface)
        };
        let params = serde_json::to_value(params).expect("invariant: `hello` serializes");
        let id = self.request(HELLO, &params)?;
        self.for_model = surface.acts_for_model();
        Ok(self.first_answer(id)?.message)
    }

    /// Adds `hosts` to `settings.egress.private_ranges` when this Connection
    /// does not act for a model and `settings` did not list its own ranges.
    pub(crate) fn allow_private_ranges(&self, settings: &mut Value, hosts: &[&String]) {
        if self.for_model {
            return;
        }
        if !settings["egress"].is_object() {
            settings["egress"] = json!({});
        }
        if settings["egress"].get("private_ranges").is_none() {
            settings["egress"]["private_ranges"] = json!(hosts);
        }
    }

    /// The token of the Daemon reached, if any.
    pub(crate) fn token(&self) -> Option<&str> {
        self.started.token.as_deref()
    }

    /// The `hello` this Connection's Client sends from `surface`: the
    /// protocol version the harness speaks, its own Product version and the
    /// token of the Daemon reached, every other field at its default, which
    /// a case sets by struct update.
    pub(crate) fn hello_params(&self, surface: Surface) -> HelloParams {
        HelloParams {
            token: self.token().map(ToOwned::to_owned),
            ..HelloParams::new(
                surface,
                ProductVersion::parse(env!("CARGO_PKG_VERSION"))
                    .expect("invariant: the workspace's version is a Product version"),
            )
        }
    }

    /// Sends a request and returns its ID.
    pub(crate) fn request(&mut self, method: &str, params: &Value) -> Result<i64, Gone> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&Request {
            jsonrpc: Version,
            id: RequestId::Number(id),
            method: method.to_owned(),
            params: Some(params.clone()),
        })?;
        Ok(id)
    }

    /// Sends a notification.
    pub(crate) fn notify(&mut self, method: &str, params: &Value) -> Result<(), Gone> {
        self.send(&Notification {
            jsonrpc: Version,
            method: method.to_owned(),
            params: Some(params.clone()),
        })
    }

    fn send(&mut self, message: &impl Serialize) -> Result<(), Gone> {
        self.send_hiding(message, "")
    }

    /// Sends `message`, which the kept exchange holds with `hidden`, as the
    /// Daemon's token, as [`REDACTED`].
    fn send_hiding(&mut self, message: &impl Serialize, hidden: &str) -> Result<(), Gone> {
        let message = serde_json::to_value(message).expect("invariant: a message serializes");
        let line = serde_json::to_vec(&message).expect("invariant: a JSON value serializes");
        let kept = match &self.started.token {
            Some(token) => redacted(&redacted(&message, hidden), token),
            None => redacted(&message, hidden),
        };
        self.exchanged
            .push(json!({ "from": self.sides.harness, "message": kept }));
        self.started
            .write_line(&line)
            .map_err(|error| Gone::Failed(error.to_string()))
    }

    /// The engine's whole answer to `method` with `params`, waiting as long
    /// as a browser's launch may take.
    pub(crate) fn call(&mut self, method: &str, params: &Value) -> Result<Value, Gone> {
        let id = self.request(method, params)?;
        Ok(self.browser_answer(id)?.message)
    }

    /// `page.goto` of `page` to `url`, and the engine's whole answer.
    pub(crate) fn goto(&mut self, page: &PageOpened, url: &str) -> Result<Value, Gone> {
        self.call(
            PAGE_GOTO.name,
            &json!({ "page_id": page.page_id, "url": url }),
        )
    }

    /// The answers to the requests `first` and `second`, in whichever order
    /// they come, each within a browser's deadline.
    pub(crate) fn both(&mut self, first: i64, second: i64) -> Result<(Value, Value), Gone> {
        let answer = self.browser_answer(first)?;
        if let Some(early) = answer
            .others
            .into_iter()
            .find(|message| message.get("method").is_none() && message["id"] == json!(second))
        {
            return Ok((answer.message, early));
        }
        Ok((answer.message, self.browser_answer(second)?.message))
    }

    /// The response to the request `id`: the next message that carries the
    /// ID and no method.
    pub(crate) fn answer(&mut self, id: i64) -> Result<Answer, Gone> {
        self.answer_within(id, DEADLINE)
    }

    /// The response to the first request a process just started reads,
    /// which may take longer.
    pub(crate) fn first_answer(&mut self, id: i64) -> Result<Answer, Gone> {
        self.answer_within(id, START_DEADLINE)
    }

    /// The response to a call that launches or closes a browser, which may
    /// take longer.
    pub(crate) fn browser_answer(&mut self, id: i64) -> Result<Answer, Gone> {
        self.answer_within(id, BROWSER_DEADLINE)
    }

    fn answer_within(&mut self, id: i64, deadline: Duration) -> Result<Answer, Gone> {
        let mut others = Vec::new();
        loop {
            let message = self.next_within(deadline)?;
            if message.get("method").is_none() && message.get("id") == Some(&json!(id)) {
                return Ok(Answer { message, others });
            }
            others.push(message);
        }
    }

    /// The next JSON message the target writes, within `deadline`; a line
    /// that is no JSON is recorded and passed over.
    pub(crate) fn next_within(&mut self, deadline: Duration) -> Result<Value, Gone> {
        loop {
            let line = match self.started.next_line(deadline) {
                Next::Line(line) => line,
                Next::Closed => return Err(Gone::Closed),
                Next::Silent => return Err(Gone::Silent(deadline.as_secs())),
                Next::Failed(error) => return Err(Gone::Failed(error.to_string())),
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                let raw = match &self.started.token {
                    Some(token) => line.replace(token.as_str(), REDACTED),
                    None => line,
                };
                self.exchanged
                    .push(json!({ "from": self.sides.target, "raw": raw }));
                continue;
            };
            let kept = match &self.started.token {
                Some(token) => redacted(&message, token),
                None => message.clone(),
            };
            self.exchanged
                .push(json!({ "from": self.sides.target, "message": kept }));
            return Ok(message);
        }
    }

    /// Whether the target closes the Connection before writing anything
    /// else.
    pub(crate) fn closes(&mut self) -> bool {
        matches!(self.started.next_line(DEADLINE), Next::Closed)
    }

    /// Answers the engine's request `id` with `result`. A message with no ID
    /// to answer takes no reply and fails the case ([`Self::finish_case`]),
    /// which goes on over a Connection that is still fine.
    pub(crate) fn reply(&mut self, id: &Value, result: &Value) -> Result<(), Gone> {
        let Some(id) = self.id_of(id) else {
            return Ok(());
        };
        self.send(&Response {
            jsonrpc: Version,
            id,
            result: result.clone(),
        })
    }

    /// Answers the engine's `secrets.resolve` request `id` with `value`,
    /// which the kept exchange holds as [`REDACTED`], as the Daemon's token:
    /// the value a program's resolver gives never reaches the result
    /// document.
    pub(crate) fn reply_secret(&mut self, id: &Value, value: &str) -> Result<(), Gone> {
        let Some(id) = self.id_of(id) else {
            return Ok(());
        };
        self.send_hiding(
            &Response {
                jsonrpc: Version,
                id,
                result: json!({ "value": value }),
            },
            value,
        )
    }

    /// Answers the engine's request `id` with a failure of the Error code
    /// `code`, of the `program` group and not retryable, as a handler that
    /// threw does.
    pub(crate) fn fail(&mut self, id: &Value, code: &str, message: &str) -> Result<(), Gone> {
        self.fail_with(
            id,
            ErrorGroup::Program,
            ErrorData {
                code: code.to_owned(),
                retryable: false,
                details: Map::new(),
            },
            message,
        )
    }

    /// Answers the engine's request `id` with a failure of `data`'s Error
    /// code in `group`, as a handler that raised an engine error does; a
    /// message with no ID to answer is taken as [`Self::reply`] takes it.
    pub(crate) fn fail_with(
        &mut self,
        id: &Value,
        group: ErrorGroup,
        data: ErrorData,
        message: &str,
    ) -> Result<(), Gone> {
        let Some(id) = self.id_of(id) else {
            return Ok(());
        };
        self.send(&ErrorResponse {
            jsonrpc: Version,
            id: Some(id),
            error: ErrorObject {
                code: group.json_rpc_class(),
                message: message.to_owned(),
                data,
            },
        })
    }

    /// The ID of an engine's request, which a reply carries back; none, noted
    /// for the case's result, for a message that has no such ID.
    fn id_of(&mut self, id: &Value) -> Option<RequestId> {
        let read = serde_json::from_value(id.clone()).ok();
        if read.is_none() {
            self.unanswered.push(id.clone());
        }
        read
    }

    /// A failed check for each message the case just run had to answer and
    /// could not, for want of an ID.
    fn drain_unanswered(&mut self) -> Vec<CaseCheck> {
        std::mem::take(&mut self.unanswered)
            .into_iter()
            .map(|id| CaseCheck {
                name: format!("the message the case answers carries a request's ID, not {id}"),
                passed: false,
            })
            .collect()
    }

    /// Opens a further Connection to the same target, before any `hello`,
    /// its messages kept apart from this one's.
    pub(crate) fn another(&self, target: &EngineTarget) -> Result<Self, StartError> {
        Ok(Self::new(self.started.another(target)?))
    }

    /// Saves the messages exchanged so far as the Connection's `hello`
    /// opening, so a later `hello` case can open its evidence with them.
    pub(crate) fn save_opening(&mut self) {
        self.opening = std::mem::take(&mut self.exchanged);
    }

    /// Moves the messages and unanswered-ID records of `other` into this
    /// Connection's evidence.
    pub(crate) fn absorb(&mut self, other: &mut Self) {
        self.exchanged.append(&mut other.exchanged);
        self.unanswered.append(&mut other.unanswered);
    }

    /// Drains this Connection's unanswered-ID checks and exchanged messages
    /// into a case's evidence, prepending the saved `hello` opening when
    /// `include_opening` is true.
    pub(crate) fn finish_case(
        &mut self,
        include_opening: bool,
        oracle_answers: Vec<OracleAnswer>,
    ) -> (Vec<CaseCheck>, Evidence) {
        let unanswered = self.drain_unanswered();
        let mut messages = std::mem::take(&mut self.exchanged);
        if include_opening {
            messages.splice(0..0, self.opening.iter().cloned());
        }
        (
            unanswered,
            Evidence {
                messages,
                oracle_answers,
                ..Evidence::default()
            },
        )
    }

    /// Moves this Connection's unanswered-ID checks and exchanged messages
    /// into `checks` and `messages`.
    pub(crate) fn flush_into(&mut self, checks: &mut Vec<CaseCheck>, messages: &mut Vec<Value>) {
        checks.extend(self.drain_unanswered());
        messages.append(&mut self.exchanged);
    }

    /// Kills the target's process at once, as a crash would; false when
    /// the Connection has no process of its own.
    pub(crate) fn kill(self) -> bool {
        self.started.kill()
    }

    /// Closes the Connection and waits for the target to exit.
    pub(crate) fn close(self) {
        self.started.close();
    }
}
