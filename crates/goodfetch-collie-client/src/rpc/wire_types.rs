//! Wire request, outcome, and notification types shared by [`super`] and its
//! callers (`call`, `connection`, `event_stream`, `feed`, `published`,
//! `redirect`).

use std::ops::Deref;
use std::sync::Arc;

use goodfetch_protocol::jsonrpc::Notification;
use goodfetch_rpc_client::deadline::Deadline;
use goodfetch_rpc_client::wire::encode_line;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::admission::{DispatchEvidence, Ticket};
use crate::error::Error;
use crate::logging;

/// Params handed to [`Outgoing`]: owned on non-daemon connections (zero extra
/// allocation), or shared via [`Arc`] on daemon connections so a `run_moved`
/// redirect can resend them without deep-cloning [`Value`] on the happy path.
pub(crate) enum OutgoingParams {
    Owned(Value),
    Shared(Arc<Value>),
}

impl Deref for OutgoingParams {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(value) => value,
            Self::Shared(value) => value,
        }
    }
}

/// Encodes `notification` as one newline-terminated wire line, logging a
/// warning and returning `None` if serialization fails.
pub(super) fn encode_notification(notification: &Notification) -> Option<Vec<u8>> {
    if let Ok(line) = encode_line(notification) {
        Some(line)
    } else {
        tracing::warn!(target: logging::CLIENT, method = %notification.method, "a notification that is no JSON was not sent");
        None
    }
}

/// Failure outcome from the Connection's RPC actor carrying any timing state
/// needed to follow a single-hop `run_moved` redirect (ADR 0038, 2026-12-28).
#[derive(Debug)]
pub(crate) struct CallFailure {
    /// The call's error (answered by the engine or raised by the Client).
    pub(crate) error: Error,
    /// Reduced explicit wire `timeout` (ms) actually written on first dispatch
    /// when queued wait lowered it; `None` when untouched or not an explicit
    /// engine-kept timeout.
    pub(crate) first_dispatched_timeout_ms: Option<u64>,
    /// Expiry instant of a Client-kept deadline (`KeptBy::Client`) when armed
    /// on the primary call, used to carry remaining wall budget across a
    /// `run_moved` redirect.
    pub(crate) client_expires_at: Option<Instant>,
}

impl CallFailure {
    pub(crate) const fn plain(error: Error) -> Self {
        Self {
            error,
            first_dispatched_timeout_ms: None,
            client_expires_at: None,
        }
    }
}

/// What a call's caller hands the Connection's tasks.
pub(crate) struct Outgoing {
    /// The operation.
    pub(crate) method: Arc<str>,
    /// Its params.
    pub(crate) params: OutgoingParams,
    /// How long the call may wait, or `None` to wait for its reply as long
    /// as the Connection lasts.
    pub(crate) timeout: Option<Deadline>,
    /// Where the reply goes.
    pub(crate) reply: oneshot::Sender<Result<Value, CallFailure>>,
    /// Where a streaming call hears its id and its notifications, as many
    /// at once as the credits it grants allow; none for a call that streams
    /// nothing.
    pub(crate) notified: Option<mpsc::Sender<Heard>>,
    /// Fired once right after the call's wire line is enqueued; `None` for
    /// calls that do not need a post-send hook. Kept separate from `notified`
    /// so non-streaming calls never take on streaming relink or error semantics.
    pub(crate) on_sent: Option<oneshot::Sender<()>>,
    /// Authoritative dispatch evidence updated synchronously under the RPC
    /// admission mutex when `Admission::dispatch` transitions this call from
    /// queued to sent (`None` for ordinary calls).
    pub(crate) dispatched: Option<DispatchEvidence>,
    /// Whether its items come on the call itself, as a page's listener's,
    /// not on the event stream: a new link resumes it only as `relink` says.
    pub(crate) streams_itself: bool,
    /// Whether reconnect may resend this call when `relink::resend` allows it
    /// (ADR 0081). `false` suppresses automatic transport replay for selected
    /// starts and selected stops.
    pub(crate) resend: bool,
}

impl Outgoing {
    pub(super) fn refuse(self, error: Error) -> CallId {
        let _gone = self
            .reply
            .send(Err(CallFailure::plain(error.in_call(&self.method))));
        CallId::default()
    }
}

/// What a streaming call hears before its reply.
#[derive(Debug)]
pub(crate) enum Heard {
    /// It was sent with this id.
    Sent(i64),
    /// The engine sent the notification `method` naming its id.
    Notified {
        /// The notification.
        method: String,
        /// Its params.
        params: Value,
    },
}

/// A call can be cancelled as soon as it is admitted. A refused call
/// has no id, and only explicit cancellation stops a call.
#[derive(Clone, Debug, Default)]
pub(crate) struct CallId(pub(super) Option<Ticket>);

impl CallId {
    pub(crate) fn get(&self) -> Option<i64> {
        self.0.map(|ticket| ticket.id)
    }
}
