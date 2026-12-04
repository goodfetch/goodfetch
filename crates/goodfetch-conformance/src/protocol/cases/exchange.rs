//! The Connection as a case with several calls in flight reads it: every
//! message read while waiting for another is kept for whoever waits for it,
//! so no call's answer is lost to another's wait, and the events the
//! case's subscription and its listening calls deliver are gathered apart.

use std::time::{Duration, Instant};

use goodfetch_protocol::connection::CANCEL;
use goodfetch_protocol::events::{CREDIT, EVENTS};
use goodfetch_protocol::page::PageOpened;
use serde_json::{Value, json};

use super::{Checks, Site, finish_run, new_page, start_run};
use crate::protocol::connection::{Connection, Gone};
use crate::protocol::target::BROWSER_DEADLINE;

/// One Connection read by a case.
pub(super) struct Exchange<'connection> {
    connection: &'connection mut Connection,
    /// The messages read while waiting for another, in order.
    kept: Vec<Value>,
    /// The calls whose events are gathered: a subscription to the event
    /// stream and the listening calls, such as `page.on`'s.
    gathered: Vec<i64>,
    /// The events they delivered so far.
    events: Vec<Value>,
}

impl<'connection> Exchange<'connection> {
    pub(super) fn new(connection: &'connection mut Connection) -> Self {
        Self {
            connection,
            kept: Vec::new(),
            gathered: Vec::new(),
            events: Vec::new(),
        }
    }

    /// Gathers the events the subscription `subscription` delivers.
    pub(super) fn with_events(mut self, subscription: i64) -> Self {
        self.gathered.push(subscription);
        self
    }

    /// Calls the listening operation `method`, such as `page.on`, whose
    /// events come on the call itself, granting it every credit it needs,
    /// and gathers its events; answers the call's id.
    pub(super) fn listen(&mut self, method: &str, params: &Value) -> Result<i64, Gone> {
        let id = self.connection.request(method, params)?;
        self.connection
            .notify(CREDIT, &json!({ "id": id, "credits": 10_000 }))?;
        self.gathered.push(id);
        Ok(id)
    }

    pub(super) fn request(&mut self, method: &str, params: &Value) -> Result<i64, Gone> {
        self.connection.request(method, params)
    }

    /// Sends a cancellation notification for the in-flight call `id`.
    pub(super) fn cancel(&mut self, id: i64) -> Result<(), Gone> {
        self.connection.notify(CANCEL, &json!({ "id": id }))
    }

    /// Answers an engine-initiated request `id` with `result`.
    pub(super) fn reply(&mut self, id: &Value, result: &Value) -> Result<(), Gone> {
        self.connection.reply(id, result)
    }

    /// Answers an engine-initiated request `id` with a program failure.
    pub(super) fn fail(&mut self, id: &Value, code: &str, message: &str) -> Result<(), Gone> {
        self.connection.fail(id, code, message)
    }

    /// Starts `run_id` with `settings` mapped for `site` and opens a page on it.
    pub(super) fn open_page(
        &mut self,
        site: &Site,
        run_id: &str,
        settings: &Value,
        checks: &mut Checks,
    ) -> Result<Option<PageOpened>, Gone> {
        start_run(self.connection, site, run_id, settings, checks)?;
        new_page(self.connection, run_id, checks)
    }

    /// Finishes `run_id` over this Exchange's Connection.
    pub(super) fn finish_run(&mut self, run_id: &str) -> Result<(), Gone> {
        finish_run(self.connection, run_id)
    }

    /// The next message the Connection reads within `deadline`, unless it is
    /// a batch of a gathered call's events, which is gathered.
    fn read(&mut self, deadline: Duration) -> Result<Option<Value>, Gone> {
        let message = self.connection.next_within(deadline)?;
        if message["method"] == json!(EVENTS)
            && self
                .gathered
                .iter()
                .any(|call| message["params"]["id"] == json!(call))
        {
            self.events.extend(
                message["params"]["events"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
            return Ok(None);
        }
        Ok(Some(message))
    }

    /// The next message other than the gathered events, a kept one first.
    pub(super) fn next(&mut self) -> Result<Value, Gone> {
        if !self.kept.is_empty() {
            return Ok(self.kept.remove(0));
        }
        loop {
            if let Some(message) = self.read(BROWSER_DEADLINE)? {
                return Ok(message);
            }
        }
    }

    /// Keeps `messages` for whoever waits for them, in order.
    pub(super) fn keep_all(&mut self, messages: Vec<Value>) {
        self.kept.extend(messages);
    }

    /// The answer to the request `id`, read within `deadline`, every other
    /// message kept.
    pub(super) fn answer_within(&mut self, id: i64, deadline: Duration) -> Result<Value, Gone> {
        if let Some(at) = self.kept.iter().position(|message| is_answer(message, id)) {
            return Ok(self.kept.remove(at));
        }
        loop {
            match self.read(deadline)? {
                Some(message) if is_answer(&message, id) => return Ok(message),
                Some(message) => self.kept.push(message),
                None => {}
            }
        }
    }

    pub(super) fn answer(&mut self, id: i64) -> Result<Value, Gone> {
        self.answer_within(id, BROWSER_DEADLINE)
    }

    /// The answer to the request `id` if it comes within `quiet`.
    pub(super) fn answered_within(
        &mut self,
        id: i64,
        quiet: Duration,
    ) -> Result<Option<Value>, Gone> {
        match self.answer_within(id, quiet) {
            Ok(answer) => Ok(Some(answer)),
            Err(Gone::Silent(_)) => Ok(None),
            Err(gone) => Err(gone),
        }
    }

    pub(super) fn call(&mut self, method: &str, params: &Value) -> Result<Value, Gone> {
        let id = self.request(method, params)?;
        self.answer(id)
    }

    /// The data of the first gathered event `name` whose data `holds`,
    /// read until it arrives, every other message kept.
    pub(super) fn until(
        &mut self,
        name: &str,
        holds: impl Fn(&Value) -> bool,
    ) -> Result<Value, Gone> {
        loop {
            if let Some(event) = self
                .events
                .iter()
                .find(|event| event["event"] == json!(name) && holds(&event["data"]))
            {
                return Ok(event["data"].clone());
            }
            if let Some(message) = self.read(BROWSER_DEADLINE)? {
                self.kept.push(message);
            }
        }
    }

    /// The data of the first gathered event `name` whose data `holds` if it
    /// arrives within `deadline`, every other message kept.
    #[expect(
        clippy::disallowed_methods,
        reason = "the synchronous harness bounds its event wait on its own thread, outside any async worker (ADR 0060's note for the harness)"
    )]
    pub(super) fn until_within(
        &mut self,
        name: &str,
        holds: impl Fn(&Value) -> bool,
        deadline: Duration,
    ) -> Result<Option<Value>, Gone> {
        let end = Instant::now() + deadline;
        loop {
            if let Some(event) = self
                .events
                .iter()
                .find(|event| event["event"] == json!(name) && holds(&event["data"]))
            {
                return Ok(Some(event["data"].clone()));
            }
            let Some(remaining) = end.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            if remaining.is_zero() {
                return Ok(None);
            }
            match self.read(remaining) {
                Ok(Some(message)) => self.kept.push(message),
                Ok(None) => {}
                Err(Gone::Silent(_)) => return Ok(None),
                Err(gone) => return Err(gone),
            }
        }
    }

    /// Reads until the target stays silent for `quiet`, gathering events
    /// and keeping every other message.
    pub(super) fn idle(&mut self, quiet: Duration) -> Result<(), Gone> {
        loop {
            match self.read(quiet) {
                Ok(Some(message)) => self.kept.push(message),
                Ok(None) => {}
                Err(Gone::Silent(_)) => return Ok(()),
                Err(gone) => return Err(gone),
            }
        }
    }

    /// How many events `name` were gathered.
    pub(super) fn count(&self, name: &str) -> usize {
        self.events
            .iter()
            .filter(|event| event["event"] == json!(name))
            .count()
    }
}

/// Whether `message` is the answer to the request `id`.
fn is_answer(message: &Value, id: i64) -> bool {
    message.get("method").is_none() && message["id"] == json!(id)
}
