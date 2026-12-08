//! The Client at the other end of a Connection, as the engine's handlers
//! see it: the handler requests the engine sends it, such as a crawl's
//! `crawl_request.handle`, and their replies (ADRs 0024 and 0069). The
//! protocol server carries each request on the Connection under an id of
//! the engine's own and routes the reply back; a sender that stops waiting
//! early, such as an attempt whose lease ended, cancels the request with
//! `$/cancel` and may still read the answer that comes (ADR 0093). Each
//! request's line is encoded once, by its sender, under the next id of the
//! Connection's own (ADR 0140's E1). A
//! Connection's end fails every request still waiting with
//! [`ClientRequestError::Gone`], which a run tells apart from a failed
//! handler. Each request is sent in a `CLIENT` span of its own, a child of
//! the sender's span, whose Trace context its params' `_meta` carries while
//! the engine exports its spans (ADR 0132).

#![expect(
    clippy::disallowed_types,
    reason = "the next request id is taken in one step, never across an `.await` or under a lock, so there is no lock order for loom to test (ADR 0060)"
)]

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use goodfetch_protocol::catalog::HandlerRequest;
use goodfetch_protocol::jsonrpc::{ErrorObject, RequestId, TraceContext};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use crate::trace;
use crate::wire::{Received, request_line};

/// How many handler requests wait for the Connection's writer before their
/// senders wait.
pub(crate) const OUTGOING_REQUESTS: usize = 64;

/// What the engine's handlers give the Connection to send.
pub(crate) enum Outgoing {
    /// A handler request on its way to the Client.
    Request {
        /// The id it is sent under.
        id: RequestId,
        /// Its method.
        method: &'static str,
        /// Its line.
        line: Vec<u8>,
        /// Where its reply goes.
        reply: oneshot::Sender<Result<Received, ErrorObject>>,
    },
    /// `$/cancel` of the request sent under this id, unless it is answered.
    Cancel(RequestId),
}

/// The Client of one Connection, to which the engine sends handler
/// requests.
#[derive(Clone, Debug)]
pub struct Client {
    requests: mpsc::Sender<Outgoing>,
    /// The id the next request is sent under.
    next_id: Arc<AtomicI64>,
}

/// Why a handler request got no answer.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ClientRequestError {
    /// The Connection ended before the reply, or the answer was read
    /// already: the Client is gone.
    #[error("the Client's Connection ended before it answered")]
    Gone,
    /// The handler answered with a failure.
    #[error("the handler failed with `{code}`: {message}")]
    Failed {
        /// Its Error code, or `handler_failed` when its failure named none.
        code: String,
        /// Whether it says a retry may succeed.
        retryable: bool,
        /// What it said.
        message: String,
        /// The code's details.
        details: Map<String, Value>,
    },
    /// The handler answered something that is not the request's result.
    #[error("the handler's answer is not the request's result: {0}")]
    Malformed(String),
}

/// Why a raw handler request got no answer (ADR 0140's E1: zero deep copy of
/// the reply payload).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ClientRawError {
    /// The Connection ended before the reply, or the answer was read
    /// already: the Client is gone.
    Gone,
    /// The handler answered with a JSON-RPC error object.
    Answered(ErrorObject),
}

/// A handler request on the Connection whose reply is returned straight as
/// [`Received`], without an intermediate `Value` copy (ADR 0140's E1).
#[derive(Debug)]
pub struct SentRaw {
    id: RequestId,
    replied: Option<oneshot::Receiver<Result<Received, ErrorObject>>>,
    requests: mpsc::Sender<Outgoing>,
    span: tracing::Span,
}

impl SentRaw {
    /// The JSON-RPC request ID this call was sent under.
    #[must_use]
    pub(crate) fn id(&self) -> &RequestId {
        &self.id
    }

    /// The handler's raw JSON result in its original wire line.
    ///
    /// # Errors
    ///
    /// `Gone` when the Connection ends first or once the answer was read, or
    /// `Answered` when the handler returned an error object.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting: the answer stays for the
    /// next call.
    pub async fn answer(&mut self) -> Result<Received, ClientRawError> {
        let replied = self.replied.as_mut().ok_or(ClientRawError::Gone)?;
        let answer = replied.await;
        self.replied = None;
        let answer = answer.map_err(|_| ClientRawError::Gone)?;
        if let Err(error) = &answer {
            trace::record_failure(&self.span, &error.data.code, error.code);
        }
        self.span = tracing::Span::none();
        answer.map_err(ClientRawError::Answered)
    }

    /// Sends the Client `$/cancel` for the request, unless it is answered
    /// already.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the `$/cancel` unsent.
    pub async fn cancel(&self) {
        let _ = self.requests.send(Outgoing::Cancel(self.id.clone())).await;
    }
}

/// A handler request on the Connection, whose answer `R` is still to come.
#[derive(Debug)]
pub struct Sent<R> {
    id: RequestId,
    /// Where its reply comes, until it is read.
    replied: Option<oneshot::Receiver<Result<Received, ErrorObject>>>,
    requests: mpsc::Sender<Outgoing>,
    /// Whether `cancel` was already called so `Drop` does not enqueue a duplicate.
    cancelled: AtomicBool,
    /// Its `CLIENT` span, which ends once its answer is read or it is
    /// dropped (ADR 0132).
    span: tracing::Span,
    answer: PhantomData<fn() -> R>,
}

impl Client {
    /// A Client whose requests go to `requests`, and the end the protocol
    /// server reads them from.
    pub(crate) fn new() -> (Self, mpsc::Receiver<Outgoing>) {
        let (requests, outgoing) = mpsc::channel(OUTGOING_REQUESTS);
        let next_id = Arc::new(AtomicI64::new(0));
        (Self { requests, next_id }, outgoing)
    }

    /// Whether its Connection ended.
    pub(crate) fn is_gone(&self) -> bool {
        self.requests.is_closed()
    }

    /// Whether `other` is the Client of the same Connection.
    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        self.requests.same_channel(&other.requests)
    }

    /// Waits until its Connection ends.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub(crate) async fn gone(&self) {
        self.requests.closed().await;
    }

    /// Sends the handler request `request` with `params`, and answers once
    /// it is on its way, its answer to be read as `R`.
    ///
    /// # Errors
    ///
    /// `Gone` when the Connection ends first.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may still send the request; its reply is then
    /// discarded.
    pub async fn send<R: DeserializeOwned>(
        &self,
        request: &'static HandlerRequest,
        params: &impl Serialize,
    ) -> Result<Sent<R>, ClientRequestError> {
        self.send_noted(request, params, |_| ()).await
    }

    /// Sends a Plugin-kind handler request `method` with `params`, returning a
    /// [`SentRaw`] whose reply stays in [`Received`] without copying (ADR
    /// 0140's E1, ADR 0104).
    ///
    /// # Errors
    ///
    /// `Gone` when the Connection ends first.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may still send the request; its reply is then
    /// discarded.
    pub async fn send_raw(
        &self,
        method: &'static str,
        params: &impl Serialize,
    ) -> Result<SentRaw, ClientRequestError> {
        let (id, replied, span) = self.enqueue_request(method, params, |_| ()).await?;
        Ok(SentRaw {
            id,
            replied: Some(replied),
            requests: self.requests.clone(),
            span,
        })
    }

    /// [`Self::send`], first giving `noted` the request's id, before the
    /// request can reach the handler: what keeps the id as the call
    /// enclosing the calls its handler makes (ADR 0080) knows it before the
    /// first of them can arrive.
    ///
    /// # Errors
    ///
    /// `Gone` when the Connection ends first.
    ///
    /// # Cancel safety
    ///
    /// As [`Self::send`]'s.
    pub async fn send_noted<R: DeserializeOwned>(
        &self,
        request: &'static HandlerRequest,
        params: &impl Serialize,
        noted: impl FnOnce(&RequestId),
    ) -> Result<Sent<R>, ClientRequestError> {
        let (id, replied, span) = self.enqueue_request(request.name, params, noted).await?;
        Ok(Sent {
            id,
            replied: Some(replied),
            requests: self.requests.clone(),
            cancelled: AtomicBool::new(false),
            span,
            answer: PhantomData,
        })
    }

    async fn enqueue_request(
        &self,
        method: &'static str,
        params: &impl Serialize,
        noted: impl FnOnce(&RequestId),
    ) -> Result<
        (
            RequestId,
            oneshot::Receiver<Result<Received, ErrorObject>>,
            tracing::Span,
        ),
        ClientRequestError,
    > {
        let span = trace::client_span(method);
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        noted(&id);
        trace::record_id(&span, &id);
        // Params that are no object carry no Trace context, as `_meta` is
        // one of an object's members.
        let line = match trace::sent(&span) {
            Some(meta) => request_line(&id, method, &WithMeta { params, meta })
                .or_else(|_| request_line(&id, method, params)),
            None => request_line(&id, method, params),
        }
        .expect("invariant: a handler request's params encode as JSON");
        let (reply, replied) = oneshot::channel();
        self.requests
            .send(Outgoing::Request {
                id: id.clone(),
                method,
                line,
                reply,
            })
            .await
            .map_err(|_| ClientRequestError::Gone)?;
        Ok((id, replied, span))
    }
}

/// A handler request's params with the Trace context of its `CLIENT` span
/// among them.
#[derive(Serialize)]
struct WithMeta<'a, P> {
    #[serde(flatten)]
    params: &'a P,
    #[serde(rename = "_meta")]
    meta: TraceContext,
}

impl<R: DeserializeOwned> Sent<R> {
    /// The handler's answer, read as `R`.
    ///
    /// # Errors
    ///
    /// `Gone` when the Connection ends first, or once the answer was read,
    /// `Failed` when the handler answered a failure, `Malformed` when its
    /// answer is not an `R`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting: the answer stays for the
    /// next call.
    pub async fn answer(&mut self) -> Result<R, ClientRequestError> {
        let replied = self.replied.as_mut().ok_or(ClientRequestError::Gone)?;
        let answer = replied.await;
        self.replied = None;
        let answer = answer.map_err(|_| ClientRequestError::Gone)?;
        if let Err(error) = &answer {
            trace::record_failure(&self.span, &error.data.code, error.code);
        }
        // The span ends with the answer.
        self.span = tracing::Span::none();
        match answer {
            Ok(result) => result
                .read()
                .map_err(|error| ClientRequestError::Malformed(error.to_string())),
            Err(error) => Err(ClientRequestError::Failed {
                code: error.data.code,
                retryable: error.data.retryable,
                message: error.message,
                details: error.data.details,
            }),
        }
    }

    /// Sends the Client `$/cancel` for the request, unless it is answered
    /// already; the answer the Client still gives is read through
    /// [`Sent::answer`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the `$/cancel` unsent.
    pub async fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.requests.send(Outgoing::Cancel(self.id.clone())).await;
    }
}

impl<R> Drop for Sent<R> {
    fn drop(&mut self) {
        if self.replied.is_some() && !*self.cancelled.get_mut() {
            let _ = self.requests.try_send(Outgoing::Cancel(self.id.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goodfetch_protocol::page::route::ROUTE_HANDLE;

    #[test]
    fn sent_drop_enqueues_cancel_when_unanswered() {
        goodfetch_test_support::runtime().block_on(async {
            let (client, mut outgoing) = Client::new();
            let sent = client
                .send::<Value>(&ROUTE_HANDLE, &serde_json::json!({}))
                .await
                .expect("send succeeds");
            let Ok(Outgoing::Request { id: sent_id, .. }) = outgoing.try_recv() else {
                panic!("expected Outgoing::Request first");
            };
            drop(sent);
            match outgoing.try_recv() {
                Ok(Outgoing::Cancel(cancel_id)) => assert_eq!(cancel_id, sent_id),
                Ok(Outgoing::Request { .. }) => panic!("expected Outgoing::Cancel, got Request"),
                Err(err) => panic!("expected Outgoing::Cancel on drop, got {err:?}"),
            }
        });
    }
}
