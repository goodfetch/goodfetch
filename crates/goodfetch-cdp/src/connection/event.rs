//! An event as the browser sent it, and the one decode of its params that
//! all its readers share (ADR 0140's `C1.event_decodes`).

use std::any::Any;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use goodfetch_counted_work::{CountedWork, Row};
use serde_json::Value;

use super::SessionId;

/// Receives an [`Event`]'s routing intent — either the browser's own session
/// or a target session — along with its connection sequence number.
pub(super) trait SessionRouter {
    /// Called when the event arrived on the browser's own session.
    fn on_browser(&mut self, number: u64);

    /// Called when the event arrived on a target's `session`.
    fn on_target(&mut self, session: &SessionId, number: u64);
}

/// An event as the browser sent it: its method, which routed it, and the
/// browser's message, which it keeps whole, so its params are decoded from
/// the message's bytes once, by the first reader that reads them, and every
/// other reader of the event takes a copy of that decode.
#[derive(Clone, Debug)]
pub struct Event {
    /// `Domain.event`.
    pub method: String,
    /// The target's session it came on; none for the browser's own.
    session: Option<SessionId>,
    /// Its number among the events the connection took in, from 1: a
    /// subscription takes those numbered after it started.
    number: u64,
    /// The browser's message.
    message: Bytes,
    /// Where its params are in `message`; none when it has none.
    params: Option<Range<usize>>,
    /// Its params as the first reader decoded them; none when they did not
    /// read as that reader's.
    decoded: OnceLock<Option<Arc<dyn Any + Send + Sync>>>,
    /// Where each decode of its params is counted (ADR 0140's
    /// `C1.event_decodes`).
    work: CountedWork,
}

impl PartialEq for Event {
    fn eq(&self, other: &Self) -> bool {
        self.method == other.method && self.params() == other.params()
    }
}

/// Identifying header fields of a CDP event frame received on a connection.
pub(super) struct EventHeader {
    pub(super) method: String,
    pub(super) session: Option<SessionId>,
    pub(super) number: u64,
}

impl Event {
    /// The event `method` with `params`, as a browser sends one on its own
    /// session, numbered 0, as no connection took it in; its decodes are
    /// counted on a work of its own.
    pub fn new(method: impl Into<String>, params: &Value) -> Self {
        let message =
            Bytes::from(serde_json::to_vec(params).expect("invariant: a JSON value serializes"));
        let params = Some(0..message.len());
        Self::sent(
            EventHeader {
                method: method.into(),
                session: None,
                number: 0,
            },
            message,
            params,
            CountedWork::default(),
        )
    }

    /// The event `header.method` the browser sent on `header.session` as
    /// `message`, the `header.number`th the connection took in, its params at
    /// `params` in it; its decodes are counted on `work`.
    pub(super) fn sent(
        header: EventHeader,
        message: Bytes,
        params: Option<Range<usize>>,
        work: CountedWork,
    ) -> Self {
        Self {
            method: header.method,
            session: header.session,
            number: header.number,
            message,
            params,
            decoded: OnceLock::new(),
            work,
        }
    }

    /// Whether this event belongs to CDP `domain` (e.g. `"Network"` for
    /// `"Network.requestWillBeSent"`).
    pub fn in_domain(&self, domain: &str) -> bool {
        self.method
            .strip_prefix(domain)
            .is_some_and(|rest| rest.starts_with('.'))
    }

    /// Whether this event's method is one of `methods`.
    pub fn is_any(&self, methods: &[&str]) -> bool {
        methods.contains(&self.method.as_str())
    }

    /// Whether this event came on `session`.
    pub fn is_on(&self, session: &SessionId) -> bool {
        self.session.as_ref() == Some(session)
    }

    /// Routes this event to `router` by whether it arrived on the browser's
    /// own session or a target's session, along with its connection sequence
    /// number.
    pub(super) fn route_to(&self, router: &mut dyn SessionRouter) {
        match &self.session {
            Some(session) => router.on_target(session, self.number),
            None => router.on_browser(self.number),
        }
    }

    /// Its params' JSON text: `null` when it has none.
    fn params(&self) -> &[u8] {
        self.params
            .clone()
            .map_or(b"null".as_slice(), |params| &self.message[params])
    }

    /// Its params decoded as a raw JSON value (`Value::Null` when absent),
    /// for a raw CDP session's event stream (ADR 0085, ticket #751).
    pub fn raw_params(&self) -> Value {
        self.work.count(Row::CdpEventDecodes);
        serde_json::from_slice(self.params()).unwrap_or(Value::Null)
    }

    /// Its params borrowed as raw JSON text (`null` when absent), without
    /// decoding into a [`Value`] tree, for forwarding a raw CDP session's
    /// event in a single encode (ADRs 0085 and 0140, ticket #1304).
    pub fn raw_params_json(&self) -> Option<&serde_json::value::RawValue> {
        let text = std::str::from_utf8(self.params()).ok()?;
        serde_json::from_str::<&serde_json::value::RawValue>(text).ok()
    }

    /// The bytes it holds, which count against its readers' quota.
    pub(super) fn bytes(&self) -> usize {
        self.message.len()
    }

    /// Its params as `E`'s, when it is `E`, decoded from the browser's
    /// message by the first reader and copied for every other; params that
    /// do not read as `E`'s, which only a browser the bindings do not match
    /// sends, are logged at `warn` once, with the method, never with the
    /// params.
    pub fn read<E: crate::Event>(&self) -> Option<E> {
        if self.method != E::METHOD {
            return None;
        }
        let decoded = self.decoded.get_or_init(|| {
            self.decode::<E>()
                .map(|params| Arc::new(params) as Arc<dyn Any + Send + Sync>)
        });
        match decoded {
            None => None,
            // Two event types of one method: the second decodes its own.
            Some(decoded) => decoded
                .downcast_ref::<E>()
                .cloned()
                .or_else(|| self.decode::<E>()),
        }
    }

    /// Its params decoded as `E`'s, counted.
    fn decode<E: crate::Event>(&self) -> Option<E> {
        self.work.count(Row::CdpEventDecodes);
        serde_json::from_slice::<E>(self.params())
            .inspect_err(|_| {
                tracing::warn!(
                    cdp.method = E::METHOD,
                    "the browser sent an event whose params do not read as the bindings say"
                );
            })
            .ok()
    }
}
