//! Live actions forwarded to the engine that owns a Run (ADR 0031): an
//! engine that cannot take a Run's writer lock asks the owner the Run index
//! names. A Daemon of the engine's major is reached with the token of its
//! runtime file, and an endpoint no running Daemon of the major publishes
//! gets no call; an Attached engine is reached at its private endpoint,
//! with the token its token file holds. An owner that does not own the Run
//! answers `run_not_owned`. A read of a Run another engine works goes to
//! that engine the same way, and its answer, a result or a failure, is the
//! read's (ADR 0102).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, HelloParams, ProductVersion, StoppedBy, Surface};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::jsonrpc::{
    ErrorObject, META, Message, Request, RequestId, RequestMeta, TraceContext, Version,
};
use goodfetch_protocol::run::{RUN_ABORT, RunAbortParams, RunId, RunOwner, RunReport};
use goodfetch_protocol::settings::TIMEOUT_CLOSE;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::attached::read_token;
use crate::clock::Clock;
use crate::daemon::files::DaemonFiles;
use crate::deadline::Deadline;
use crate::home::Home;
use crate::runs::{Aborter, ForwardAnswer, ForwardDeadline, ForwardedCall, Forwarder};
use crate::settings::Settings;
use crate::tasks::TaskOwner;
use crate::transport::Connection;
use crate::{trace, transport};

#[cfg(test)]
mod tests;
mod to_the_daemon;

pub use to_the_daemon::DaemonReach;
pub(crate) use to_the_daemon::{ThroughTheReach, answered_failure};

/// Why a forwarded call came to nothing.
#[derive(Debug, thiserror::Error)]
enum NoAnswer {
    /// The owner could not be reached.
    #[error("no Connection: {0}")]
    Unconnected(#[source] io::Error),
    /// The owner refused the Connection.
    #[error("`hello` answered `{0}`")]
    HelloRefused(String),
    /// The owner did not answer `hello` within [`HELLO_DEADLINE`].
    #[error("no answer to `hello`")]
    HelloUnanswered,
    /// `hello`'s answer could not be read.
    #[error("`hello` unread: {0}")]
    HelloUnread(#[source] io::Error),
    /// The Connection ended before `hello` was answered.
    #[error("the Connection closed before `hello` was answered")]
    HelloClosed,
    /// The owner did not answer the call within its deadline.
    #[error("no answer to `{0}`")]
    CallUnanswered(String),
    /// A call could not be written.
    #[error("`{method}` not sent: {error}")]
    NotSent {
        /// The call's method.
        method: String,
        /// The OS's error.
        #[source]
        error: io::Error,
    },
    /// An answer could not be read.
    #[error("{0}")]
    Unread(#[source] io::Error),
    /// The Connection ended before the answer.
    #[error("the Connection closed")]
    Closed,
    /// This engine stopped while waiting for the answer.
    #[error("this engine stopped waiting")]
    Cancelled,
    /// An abort answered with the failure of this code.
    #[error("answered `{0}`")]
    Failed(String),
    /// An abort's answer is no Run report.
    #[error("no Run report: {0}")]
    NoReport(#[source] serde_json::Error),
}

impl NoAnswer {
    /// Classifies a failed forwarded call into whether the owner could not be
    /// reached before receiving the call, accepted the call without answering,
    /// or this engine stopped waiting.
    fn as_forwarded_call(&self) -> ForwardedCall {
        match self {
            Self::Unconnected(_)
            | Self::HelloRefused(_)
            | Self::HelloUnanswered
            | Self::HelloUnread(_)
            | Self::HelloClosed
            | Self::NotSent { .. } => ForwardedCall::Unreachable,
            Self::CallUnanswered(_)
            | Self::Unread(_)
            | Self::Closed
            | Self::Failed(_)
            | Self::NoReport(_) => ForwardedCall::Unanswered,
            Self::Cancelled => ForwardedCall::Cancelled,
        }
    }
}

/// Forwards to the owner the Run index names: a Daemon of one major, or an
/// Attached engine.
pub(crate) struct ToOwner {
    /// The Goodfetch home, which holds the Daemon's runtime file.
    pub(crate) home: Home,
    /// This engine's Product version, which names the major.
    pub(crate) version: ProductVersion,
    /// The engine's clock, which times the `hello` and the call.
    pub(crate) clock: Clock,
    /// The machine's settings, whose `timeout.close` bounds the call.
    pub(crate) settings: Settings,
}

impl ToOwner {
    /// How long the owner has to answer the forwarded call once it accepted
    /// `hello`: what the `timeout.close` of the engine's snapshot of the
    /// machine's settings gives a stop, its default
    /// when the machine's settings cannot be read, since an abort waits for
    /// the Run's next safe point. This engine holds none of the settings of
    /// a Run another engine works. An owner that answers nothing by then
    /// counts as one that did not take the action, so the abort retries the
    /// writer lock rather than waiting forever.
    async fn answer_deadline(&self) -> Duration {
        let machine = self.settings.snapshot().await;
        let resolved = machine
            .resolved()
            .inspect_err(|error| {
                tracing::warn!(%error, "`timeout.close` cannot be read, so a forwarded call waits for its default");
            })
            .ok();
        Deadline::of_resolved(resolved, &TIMEOUT_CLOSE).duration()
    }

    /// Where `owner` listens and the token its `hello` takes; `None` when
    /// it cannot be reached.
    async fn reach(&self, owner: &RunOwner, tasks: &TaskOwner) -> Option<(DaemonEndpoint, String)> {
        match owner {
            RunOwner::Daemon(endpoint) => {
                let files = DaemonFiles::of(&self.home, &self.version);
                let running = tasks.blocking(move || files.running()).await.ok()??;
                (&running.endpoint == endpoint)
                    .then(|| (running.endpoint, running.token.expose().to_owned()))
            }
            RunOwner::Attached(private) => {
                let token_file = private.token_file.clone();
                let token = tasks.blocking(move || read_token(&token_file)).await.ok()?;
                Some((private.address.clone(), token))
            }
            RunOwner::GroupMember(_) => None,
        }
    }
}

impl ToOwner {
    /// The `hello` that opens a Connection to an owner whose token is
    /// `token`, as the Rust SDK's.
    fn hello(&self, token: String, needs: Product) -> HelloParams {
        self.hello_from(Surface::Rust, token, needs)
    }

    /// As [`Self::hello`], from `surface`.
    fn hello_from(&self, surface: Surface, token: String, needs: Product) -> HelloParams {
        HelloParams {
            token: Some(token),
            needs: Some(needs),
            ..HelloParams::new(surface, self.version.clone())
        }
    }
}

impl Forwarder for ToOwner {
    fn abort<'a>(
        &'a self,
        owner: &'a RunOwner,
        run_id: &'a RunId,
        by: &'a Aborter,
        tasks: &'a TaskOwner,
    ) -> Pin<Box<dyn Future<Output = Option<RunReport>> + Send + 'a>> {
        Box::pin(async move {
            let (endpoint, token) = self.reach(owner, tasks).await?;
            let params = RunAbortParams {
                run_id: run_id.clone(),
                forwarded: true,
            };
            // A person's abort reaches the owner as the CLI's, a person's
            // Client, so the owner names the person, the same OS user.
            let surface = match by.stopped_by() {
                StoppedBy::Person => Surface::Cli,
                StoppedBy::Client | StoppedBy::Program | StoppedBy::Browser => Surface::Rust,
            };
            let hello = self.hello_from(surface, token, Product::Collie);
            let deadline = Some(self.answer_deadline().await);
            let answered = self
                .call(
                    &endpoint,
                    &hello,
                    RUN_ABORT.name,
                    &params,
                    deadline,
                    Some(tasks.token()),
                )
                .await;
            let report = match answered {
                Ok(Ok(report)) => serde_json::from_value(report).map_err(NoAnswer::NoReport),
                Ok(Err(failure)) => Err(NoAnswer::Failed(failure.data.code)),
                Err(reason) => Err(reason),
            };
            match report {
                Ok(report) => Some(report),
                Err(reason) => {
                    tracing::debug!(%run_id, %owner, %reason, "the Run's owner did not stop it");
                    None
                }
            }
        })
    }

    fn forward<'a>(
        &'a self,
        owner: &'a RunOwner,
        needs: Product,
        method: &'static str,
        params: Value,
        deadline: ForwardDeadline,
        tasks: &'a TaskOwner,
    ) -> ForwardAnswer<'a> {
        Box::pin(async move {
            let Some((endpoint, token)) = self.reach(owner, tasks).await else {
                return if tasks.token().is_cancelled() {
                    ForwardedCall::Cancelled
                } else {
                    ForwardedCall::Unreachable
                };
            };
            let hello = self.hello(token, needs);
            let deadline = match deadline {
                ForwardDeadline::Default => Some(self.answer_deadline().await),
                ForwardDeadline::None => None,
            };
            match self
                .call(
                    &endpoint,
                    &hello,
                    method,
                    &params,
                    deadline,
                    Some(tasks.token()),
                )
                .await
            {
                Ok(answer) => ForwardedCall::Answered(answer),
                Err(reason) => {
                    tracing::debug!(%owner, method, %reason, "the Run's owner did not answer a forwarded call");
                    reason.as_forwarded_call()
                }
            }
        })
    }
}

impl ToOwner {
    /// Opens a Connection to `owner`, says `hello`, sends `method` with
    /// `params` and reads its answer: its result, or the failure it
    /// answered; [`NoAnswer`] when it gave neither, or not within
    /// `deadline` once it accepted `hello`, when there is one. The call is
    /// a request the engine sends, so it opens a `CLIENT` span, whose
    /// Trace context its `_meta` carries (ADR 0132); `hello` opens the
    /// Connection and carries none.
    async fn call(
        &self,
        owner: &DaemonEndpoint,
        hello: &HelloParams,
        method: &'static str,
        params: &impl serde::Serialize,
        deadline: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Result<Value, ErrorObject>, NoAnswer> {
        let span = trace::client_span(method);
        let mut params = serde_json::to_value(params).expect("invariant: params encode");
        // A raw call's request keeps its raw mark on its way to the owner,
        // whose Run trace records it (ADR 0099), and a model call keeps its
        // `acting_for_model` restriction (ADR 0092).
        let raw = trace::in_raw_call();
        let acting_for_model = trace::in_model_call();
        let sent = trace::sent(&span);
        if (raw || acting_for_model || sent.is_some())
            && let Value::Object(members) = &mut params
        {
            let TraceContext {
                traceparent,
                tracestate,
            } = sent.unwrap_or_default();
            let meta = RequestMeta {
                traceparent,
                tracestate,
                raw,
                form: None,
                acting_for_model,
            };
            members.insert(
                META.to_owned(),
                serde_json::to_value(meta).expect("invariant: a request's `_meta` encodes as JSON"),
            );
        }
        let answer = async {
            let connection = transport::connect_daemon(owner)
                .await
                .map_err(NoAnswer::Unconnected)?;
            self.exchange(connection, hello, (method, &params), deadline, cancel)
                .await
        }
        .instrument(span.clone())
        .await;
        if let Ok(answered) = &answer {
            trace::record_id(&span, &RequestId::Number(CALL));
            if let Err(failure) = answered {
                trace::record_failure(&span, &failure.data.code, failure.code);
            }
        }
        answer
    }

    /// [`Self::call`]'s exchange on the Connection, under its span.
    async fn exchange(
        &self,
        connection: Connection,
        hello: &HelloParams,
        (method, params): (&str, &Value),
        deadline: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Result<Value, ErrorObject>, NoAnswer> {
        let (reader, mut writer) = connection.split();
        let mut lines = BufReader::new(reader).lines();
        send(&mut writer, 0, HELLO, hello).await?;
        let hello_deadline = self.settings.waits().await.forward_hello_deadline;
        let hello_answer = tokio::select! {
            answer = reply(&mut lines, 0) => answer.map_err(|error| match error {
                NoAnswer::Unread(io) => NoAnswer::HelloUnread(io),
                NoAnswer::Closed => NoAnswer::HelloClosed,
                other => other,
            })?,
            () = self.clock.sleep(hello_deadline) => return Err(NoAnswer::HelloUnanswered),
            () = cancelled(cancel) => return Err(NoAnswer::Cancelled),
        };
        hello_answer.map_err(|failure| NoAnswer::HelloRefused(failure.data.code))?;
        send(&mut writer, CALL, method, params).await?;
        let answer = if let Some(deadline) = deadline {
            tokio::select! {
                answer = reply(&mut lines, CALL) => answer?,
                () = self.clock.sleep(deadline) => {
                    return Err(NoAnswer::CallUnanswered(method.to_owned()));
                }
                () = cancelled(cancel) => return Err(NoAnswer::Cancelled),
            }
        } else {
            tokio::select! {
                answer = reply(&mut lines, CALL) => answer?,
                () = cancelled(cancel) => return Err(NoAnswer::Cancelled),
            }
        };
        let _ = writer.shutdown().await;
        Ok(answer)
    }
}

/// Resolves once `token` is cancelled, or pends forever when `None`.
async fn cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// The id the forwarded call goes under, after `hello`'s `0`.
const CALL: i64 = 1;

/// The answer to the call `id`, its result or its failure, skipping every
/// other message.
async fn reply(
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    id: i64,
) -> Result<Result<Value, ErrorObject>, NoAnswer> {
    loop {
        let line = lines
            .next_line()
            .await
            .map_err(NoAnswer::Unread)?
            .ok_or(NoAnswer::Closed)?;
        match serde_json::from_str::<Message>(&line) {
            Ok(Message::Response(response)) if response.id == RequestId::Number(id) => {
                return Ok(Ok(response.result));
            }
            Ok(Message::Error(failure)) if failure.id == Some(RequestId::Number(id)) => {
                return Ok(Err(failure.error));
            }
            _ => {}
        }
    }
}

/// Sends the call `id` of `method` with `params`.
async fn send(
    writer: &mut transport::ConnectionWriter,
    id: i64,
    method: &str,
    params: &impl serde::Serialize,
) -> Result<(), NoAnswer> {
    let request = Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: method.to_owned(),
        params: Some(serde_json::to_value(params).expect("invariant: params encode")),
    };
    let mut line = serde_json::to_vec(&request).expect("invariant: a request encodes");
    line.push(b'\n');
    let sent = match writer.write_all(&line).await {
        Ok(()) => writer.flush().await,
        Err(error) => Err(error),
    };
    sent.map_err(|error| NoAnswer::NotSent {
        method: method.to_owned(),
        error,
    })
}
