//! Caller-facing RPC handle ([`Sender`]): submits calls, streaming calls,
//! credits, notifications, cancellations, and `hello`/relink configuration to
//! the Connection's correlating task while enforcing opening-process ownership.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;

use goodfetch_protocol::connection::EngineInstance;
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::{Notification, Version};
use goodfetch_protocol::settings::SettingLimit;
use serde::Deserialize as _;
use serde_json::Value;

use super::admission::Commands;
use super::{CallId, Command, Outgoing, encode_notification, named};
use crate::error::Error;
use crate::opening_process::OpeningProcess;
use crate::relink::Relinking;
use crate::sync::Mutex;
use crate::trace_context::{self, TraceContext, TraceContextSource};

/// The handle every call goes through: cheap to clone, `Send + Sync`.
#[derive(Clone, Debug)]
pub(crate) struct Sender {
    commands: Arc<Commands>,
    opener: OpeningProcess,
    /// What reads the Trace context each call carries, when the SDK has
    /// one (ADR 0132).
    trace_context_source: Option<Arc<dyn TraceContextSource>>,
    /// Resolved `timeout.*` settings from the engine's last `hello` answer.
    timeouts: Arc<Mutex<BTreeMap<String, SettingLimit>>>,
}

impl Sender {
    pub(super) fn new(
        commands: Arc<Commands>,
        opener: OpeningProcess,
        trace_context_source: Option<Arc<dyn TraceContextSource>>,
        timeouts: Arc<Mutex<BTreeMap<String, SettingLimit>>>,
    ) -> Self {
        Self {
            commands,
            opener,
            trace_context_source,
            timeouts,
        }
    }

    /// The calling thread's Trace context, which a call reads as it
    /// becomes a future, on the thread that makes it, or a blocking call's
    /// caller's (ADR 0132).
    pub(crate) fn trace_context(&self) -> Option<TraceContext> {
        trace_context::current(self.trace_context_source.as_deref())
    }

    /// `connection_forked` unless the calling process opened the
    /// Connection.
    pub(crate) fn ensure_opener(&self) -> Result<(), Error> {
        self.opener.ensure_current()
    }

    /// Whether the calling process opened the Connection.
    pub(crate) fn in_opener(&self) -> bool {
        self.opener.is_current()
    }

    /// Sends `call`; its reply fails as the Connection ended once it has.
    pub(crate) fn call(&self, call: Outgoing) {
        self.send_call(call, None, false);
    }

    /// A stream or a save can be dropped before it hears its sent id.
    pub(crate) fn stream(&self, call: Outgoing) -> CallId {
        self.send_call(call, None, true)
    }

    /// Sends the streaming call `call` and grants it `credits` with
    /// `$/credit` right after it, before any message sent after this one,
    /// whose caller cannot wait to hear its id first. Its caller cancels it
    /// with [`Sender::cancel_call`], even when it stopped listening before
    /// it was sent.
    pub(crate) fn call_granting(&self, call: Outgoing, credits: u32) -> CallId {
        self.send_call(call, Some(credits), true)
    }

    /// Sends `call` and notes its id, so that its caller, who cannot wait
    /// to hear it, cancels it with [`Sender::cancel_call`] once it stops
    /// waiting for its reply: queued, it is never sent, and sent, it gets
    /// `$/cancel` when `engine_cancels`, as the catalog says of its
    /// operation (ADR 0080).
    pub(crate) fn call_noted(&self, call: Outgoing, engine_cancels: bool) -> CallId {
        self.send_call(call, None, engine_cancels)
    }

    fn send_call(&self, call: Outgoing, credits: Option<u32>, engine_cancels: bool) -> CallId {
        if let Err(forked) = self.ensure_opener() {
            return call.refuse(forked);
        }
        self.commands.submit(call, credits, engine_cancels)
    }

    /// Grants the streaming call `id` `credits` more items with
    /// `$/credit`.
    pub(crate) fn credit(&self, id: i64, credits: u32) {
        self.notification(&goodfetch_rpc_client::wire::credit_notification(
            id, credits,
        ));
    }

    /// Sends a JSON-RPC notification of `method` with `params`.
    pub(crate) fn notify(&self, method: &str, params: Value) {
        self.notification(&Notification {
            jsonrpc: Version,
            method: method.to_owned(),
            params: Some(params),
        });
    }

    fn notification(&self, notification: &Notification) {
        if !self.in_opener() {
            return;
        }
        let Some(line) = encode_notification(notification) else {
            return;
        };
        let params = notification.params.as_ref();
        let credits = if notification.method == CREDIT {
            params
                .and_then(|params| CreditParams::deserialize(params).ok())
                .map(|credit| credit.credits)
        } else {
            None
        };
        self.commands.notify(line, named(params), credits);
    }

    /// Cancels the call `call`, made before this, whether or not its id
    /// was heard yet: one still queued is never sent, and one sent gets
    /// `$/cancel`, when the engine cancels it, after it and before anything
    /// sent after this; one no longer waiting for its reply (answered, or
    /// failed by the Connection) is not cancelled.
    pub(crate) fn cancel_call(&self, call: &CallId) {
        if self.in_opener()
            && let Some(ticket) = call.0
        {
            self.commands.cancel(ticket);
        }
    }

    /// Configures the Connection with the cap on calls in flight and resolved
    /// `timeout.*` settings the engine's `hello` answered, before any call
    /// but `hello` is made.
    pub(crate) fn greeted(&self, cap: Option<NonZeroU64>, timeouts: Vec<SettingLimit>) {
        *self.timeouts.lock() = timeouts
            .iter()
            .map(|limit| (limit.key.clone(), limit.clone()))
            .collect();
        self.hand(Command::Greeted { cap, timeouts });
    }

    /// The timeout setting `key` resolved by the engine's last `hello`
    /// answer, if any.
    pub(crate) fn timeout_setting(&self, key: &str) -> Option<SettingLimit> {
        self.timeouts.lock().get(key).cloned()
    }

    /// Reaches the engine again as `relinking` says whenever the link
    /// drops from now on, sending again the calls made from now on that
    /// [`crate::relink::resend`] lets it, before any call but `hello` is made;
    /// `instance` is the one `hello` answered.
    pub(crate) fn relink_with(&self, relinking: Relinking, instance: EngineInstance) {
        self.hand(Command::Relink(Arc::new(relinking), instance));
    }

    /// Ends the Connection without waiting.
    pub(crate) fn close(&self) {
        self.hand(Command::Close);
    }

    /// Whether the Connection's admission state has already been closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }

    /// Hands `command` to the Connection's tasks, unless they ended or the
    /// calling process is not the opener, where they never run.
    fn hand(&self, command: Command) {
        if self.in_opener() {
            self.commands.hand(command);
        }
    }
}
