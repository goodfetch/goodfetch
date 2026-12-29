//! Reading a page response's [`BodyHandle`] strictly by Connection locality
//! (ADR 0024): local Connections (`attached` and local `daemon`) read
//! `handle.path` directly on the Connection's blocking pool (zero `page.body`
//! RPCs), while Exposed Daemon Connections (`is_exposed() == true`) always
//! stream `page.body` under `$/credit` and `timeout.wait` with zero local
//! file opens, single-hop `run_moved` redirects before the first chunk,
//! incremental chunk validation with immediate `$/cancel`, and final size and
//! SHA-256 verification.

#[cfg(test)]
mod tests;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::page::{
    BodyHandle, CHUNK, CHUNK_BYTES, Chunk, PAGE_BODY, PageBodyParams, PageBodyRead,
};
use goodfetch_protocol::settings::{SettingLimit, TIMEOUT_WAIT};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot};

use super::save::CHUNKS_AHEAD;
use super::{Core, to_value};
use crate::call;
use crate::error::Error;
use crate::rpc::{CallFailure, CallId, Deadline, Heard, Outgoing, OutgoingParams, Sender};
use crate::trace_context;

/// The catalog default for `timeout.wait` (30 s), used when `hello.timeouts`
/// does not name `timeout.wait`.
pub(super) fn default_wait_timeout() -> Duration {
    let millis = (TIMEOUT_WAIT.default)()
        .as_u64()
        .expect("invariant: `timeout.wait` defaults to a duration in milliseconds");
    Duration::from_millis(millis)
}

/// Resolves the Connection's `timeout.wait` bound from `hello.timeouts`:
/// - a positive integer (`>= 1` ms) bounds remote `page.body` calls to that
///   duration;
/// - `null` or `0` leaves `page.body` unbounded (`None`);
/// - an absent entry falls back to [`default_wait_timeout`] (30 s).
pub(super) fn resolve_wait_timeout(timeouts: &[SettingLimit]) -> Option<Duration> {
    match timeouts
        .iter()
        .rev()
        .find(|limit| limit.key == TIMEOUT_WAIT.name)
    {
        Some(limit) => limit
            .value
            .as_u64()
            .filter(|&millis| millis >= 1)
            .map(Duration::from_millis),
        None => Some(default_wait_timeout()),
    }
}

impl Core {
    /// Reads a response body's bytes strictly according to Connection locality:
    /// local engines read `handle.path` directly with zero RPCs, while Exposed
    /// Daemons always stream `page.body` with zero local file opens.
    pub(crate) async fn read_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        if self.is_exposed() {
            self.stream_remote_body(handle).await
        } else {
            self.read_local_body(handle).await
        }
    }

    async fn read_local_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        self.run_blocking(move || {
            let path = PathBuf::from(handle.path);
            let unreadable = |source| Error::body_unreadable(&path, source);
            #[expect(
                clippy::disallowed_methods,
                reason = "a blocking task on the Connection's tracker reads the file"
            )]
            let bytes = std::fs::read(&path).map_err(unreadable)?;
            if u64::try_from(bytes.len()).ok() != Some(handle.size) {
                return Err(unreadable(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the file holds {} bytes where the body has {}",
                        bytes.len(),
                        handle.size
                    ),
                )));
            }
            Ok(bytes)
        })
        .await
    }

    async fn stream_remote_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        let expected_size = usize::try_from(handle.size).map_err(|_| {
            Error::body_unavailable(
                format!(
                    "the response body's declared size of {} bytes exceeds addressable memory",
                    handle.size
                ),
                None,
            )
        })?;
        let params = PageBodyParams {
            run_id: handle.run_id,
            body: handle.body.clone(),
        };
        let mut params = to_value(&params)?;
        trace_context::carry(&mut params, self.0.sender.trace_context());
        let timeout = self.wait_timeout();
        let deadline = timeout.map(call::kept_by_client);
        let method_arc: Arc<str> = Arc::from(PAGE_BODY.name);
        let (call_params, redirect_saved) = if self.0.redirect.is_enabled() {
            let shared = Arc::new(params);
            (
                OutgoingParams::Shared(Arc::clone(&shared)),
                Some((Arc::clone(&method_arc), shared)),
            )
        } else {
            (OutgoingParams::Owned(params), None)
        };

        // Declared BEFORE `reading` so dropping this future mid-redirect cancels
        // the redirected call (`$/cancel`) before closing the temporary channel.
        let mut _redirect_guard = None;
        let mut reading = ReadingBody::new(self.0.sender.clone(), handle.size, expected_size);
        let result = match run_body_call(
            &self.0.sender,
            method_arc,
            call_params,
            deadline,
            &mut reading,
        )
        .await?
        {
            Ok(value) => value,
            Err(failure)
                if !reading.received_any
                    && failure.error.code() == ErrorCode::RUN_MOVED
                    && let Some(advertise_url) = failure
                        .error
                        .detail_text("advertise_url")
                        .map(str::to_owned)
                    && let Some((redir_method, shared)) = redirect_saved =>
            {
                let (guard, redirect_deadline) = self
                    .0
                    .redirect
                    .open_channel_for_save(
                        &advertise_url,
                        failure.client_expires_at,
                        timeout,
                        &redir_method,
                        failure.error,
                    )
                    .await?;
                let redirect_sender = guard.sender().clone();
                _redirect_guard = Some(guard);
                reading.reset_for_redirect(redirect_sender);
                run_body_call(
                    &reading.sender.clone(),
                    redir_method,
                    OutgoingParams::Shared(shared),
                    redirect_deadline,
                    &mut reading,
                )
                .await?
                .map_err(|redirect_failure| normalize_body_call_error(redirect_failure.error))?
            }
            Err(failure) => return Err(normalize_body_call_error(failure.error)),
        };

        let reply: PageBodyRead = serde_json::from_value(result).map_err(|source| {
            Error::body_unavailable(
                format!("page.body returned an invalid reply: {source}"),
                Some(Box::new(source)),
            )
        })?;
        reading.finish(&reply, &handle.body)
    }
}

async fn run_body_call(
    sender: &Sender,
    method: Arc<str>,
    params: OutgoingParams,
    deadline: Option<Deadline>,
    reading: &mut ReadingBody,
) -> Result<Result<Value, CallFailure>, Error> {
    let (notified, mut heard) = mpsc::channel(CHUNKS_AHEAD as usize + 1);
    let (reply, mut replied) = oneshot::channel();
    reading.id = sender.stream(Outgoing {
        method,
        params,
        timeout: deadline,
        reply,
        notified: Some(notified),
        on_sent: None,
        dispatched: None,
        streams_itself: true,
        resend: true,
    });
    let result = loop {
        tokio::select! {
            biased;
            Some(heard) = heard.recv() => reading.hear(heard, true)?,
            result = &mut replied => break result.map_err(|_| Error::closed()),
        }
    }?;
    reading.replied = true;
    // Drain notifications buffered before the reply or error so a chunk that
    // arrived ahead of `run_moved` sets `received_any = true` and refuses the
    // redirect, and every chunk ahead of `Ok` is validated and hashed.
    while let Ok(heard) = heard.try_recv() {
        reading.hear(heard, false)?;
    }
    Ok(result)
}

/// Normalizes `page.body`'s `body_not_found` into `body_unavailable` while
/// preserving transport, deadline, cancellation, and redirect errors.
fn normalize_body_call_error(error: Error) -> Error {
    if error.code() == ErrorCode::BODY_NOT_FOUND {
        Error::body_unavailable_from(error)
    } else {
        error
    }
}

/// In-flight remote `page.body` stream state: cancels the call on drop or on
/// any chunk violation before buffering past `expected_size`.
struct ReadingBody {
    sender: Sender,
    id: CallId,
    declared_size: u64,
    expected_size: usize,
    bytes: Vec<u8>,
    hasher: Sha256,
    received_any: bool,
    replied: bool,
}

impl ReadingBody {
    fn new(sender: Sender, declared_size: u64, expected_size: usize) -> Self {
        Self {
            sender,
            id: CallId::default(),
            declared_size,
            expected_size,
            bytes: Vec::with_capacity(expected_size.min(CHUNK_BYTES)),
            hasher: Sha256::new(),
            received_any: false,
            replied: false,
        }
    }

    fn reset_for_redirect(&mut self, sender: Sender) {
        self.sender = sender;
        self.id = CallId::default();
        self.replied = false;
    }

    fn cancel_now(&mut self) {
        if !self.replied {
            self.replied = true;
            self.sender.cancel_call(&self.id);
        }
    }

    fn hear(&mut self, heard: Heard, grant_credit: bool) -> Result<(), Error> {
        match heard {
            Heard::Sent(id) => {
                if grant_credit {
                    self.sender.credit(id, CHUNKS_AHEAD);
                }
                Ok(())
            }
            Heard::Notified { method, params } if method == CHUNK => {
                self.apply_chunk(params, grant_credit)
            }
            Heard::Notified { .. } => Ok(()),
        }
    }

    fn apply_chunk(&mut self, params: Value, grant_credit: bool) -> Result<(), Error> {
        self.received_any = true;
        let chunk: Chunk = match serde_json::from_value(params) {
            Ok(chunk) => chunk,
            Err(source) => {
                self.cancel_now();
                return Err(Error::body_unavailable(
                    format!("page.body sent an invalid `$/chunk` notification: {source}"),
                    Some(Box::new(source)),
                ));
            }
        };
        let decoded = match BASE64.decode(chunk.data.as_bytes()) {
            Ok(bytes) => bytes,
            Err(source) => {
                self.cancel_now();
                return Err(Error::body_unavailable(
                    format!("page.body sent a `$/chunk` with invalid Base64 data: {source}"),
                    Some(Box::new(source)),
                ));
            }
        };
        let received_u64 = u64::try_from(self.bytes.len()).unwrap_or(u64::MAX);
        if chunk.offset != received_u64 {
            self.cancel_now();
            return Err(Error::body_unavailable(
                format!(
                    "page.body chunk offset {} did not match received byte count {received_u64}",
                    chunk.offset
                ),
                None,
            ));
        }
        let next_len = self.bytes.len().checked_add(decoded.len());
        if next_len.is_none_or(|len| len > self.expected_size) {
            self.cancel_now();
            return Err(Error::body_unavailable(
                format!(
                    "page.body streamed more bytes than the body's declared size of {} bytes",
                    self.declared_size
                ),
                None,
            ));
        }
        self.hasher.update(&decoded);
        self.bytes.extend_from_slice(&decoded);
        if grant_credit && let Some(id) = self.id.get() {
            self.sender.credit(id, 1);
        }
        Ok(())
    }

    fn finish(&mut self, reply: &PageBodyRead, expected_digest: &str) -> Result<Vec<u8>, Error> {
        if reply.size != self.declared_size {
            return Err(Error::body_unavailable(
                format!(
                    "page.body answered size {} where the body handle declared {}",
                    reply.size, self.declared_size
                ),
                None,
            ));
        }
        if self.bytes.len() != self.expected_size {
            return Err(Error::body_unavailable(
                format!(
                    "page.body ended after {} bytes where the body handle declared {}",
                    self.bytes.len(),
                    self.declared_size
                ),
                None,
            ));
        }
        let actual_digest = HEXLOWER.encode(&std::mem::take(&mut self.hasher).finalize());
        if actual_digest != expected_digest {
            return Err(Error::body_unavailable(
                format!(
                    "page.body SHA-256 digest `{actual_digest}` did not match body handle `{expected_digest}`"
                ),
                None,
            ));
        }
        Ok(std::mem::take(&mut self.bytes))
    }
}

impl Drop for ReadingBody {
    fn drop(&mut self) {
        if !self.replied {
            self.sender.cancel_call(&self.id);
        }
    }
}
