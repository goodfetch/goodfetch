//! Single-hop Daemon redirection helpers for CLI commands (ADRs 0038, 0055,
//! and 0060): validates `advertise_url`, dials a temporary WebSocket via
//! `goodfetch-collie-client`'s `open_advertise_websocket`, wraps it in
//! [`Link::from_halves`] (sharing wire recording and `SIGINT`/`SIGTERM`
//! handling), and completes `hello` within the tighter of `timeout.connect`
//! and any explicit call `timeout`.

use std::path::PathBuf;
use std::time::Duration;

use goodfetch_collie_client::ConnectTimeout;
use goodfetch_collie_client::transport::{AdvertiseDialError, open_advertise_websocket};
use goodfetch_engine::CallError;
use goodfetch_protocol::connection::{
    DEADLINE_EXCEEDED, DeadlineExceededDetails, HELLO, HelloParams, WaitedFor,
};
use goodfetch_protocol::group::RUN_MOVED;
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::settings::{RunOrigin, SettingLimit, SettingsLayer};
use serde_json::{Map, Value};

use super::super::link::{Interrupts, Link, Opening, connection_lost_at, unreachable};
use super::Answer;

/// Single-hop Daemon redirection configuration enabled only on Daemon
/// Connections and omitted on Attached engines (ADR 0055).
#[derive(Clone)]
pub(super) struct DaemonRedirectConfig {
    pub(super) ca_file: Option<PathBuf>,
    pub(super) connect_timeout: ConnectTimeout,
    pub(super) hello: HelloParams,
}

/// Request ID used for `hello` on a temporary redirected WebSocket.
const REDIRECT_HELLO_ID: i64 = 1;

/// First call ID used on a temporary redirected WebSocket (after `hello`).
pub(super) const REDIRECT_CALL_ID: i64 = 2;

/// Extracts a non-empty `advertise_url` from a `run_moved` [`ErrorObject`].
pub(super) fn run_moved_advertise_url(error: &ErrorObject) -> Option<&str> {
    if error.data.code != RUN_MOVED.name {
        return None;
    }
    error
        .data
        .details
        .get("advertise_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
}

/// Builds a canonical `run_moved` [`ErrorObject`] for a `StreamRedirect` that
/// cannot be followed (global subscription, invalid URL, or second hop).
pub(super) fn stream_redirect_error(
    run_id: Option<&str>,
    owner: &str,
    url: &str,
    message: String,
) -> ErrorObject {
    let mut details = Map::new();
    if let Some(run_id) = run_id {
        details.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    }
    if !owner.is_empty() {
        details.insert("owner".to_owned(), Value::String(owner.to_owned()));
    }
    if !url.is_empty() {
        details.insert("advertise_url".to_owned(), Value::String(url.to_owned()));
    }
    CallError::new(&RUN_MOVED, message, &Value::Object(details)).to_error_object()
}

/// Which timeout bound governs a redirected handshake: `timeout.connect` or a
/// strictly tighter explicit call `timeout` parameter.
enum HandshakeLimit {
    Connect(ConnectTimeout),
    ExplicitCallTimeout(u64),
}

impl HandshakeLimit {
    fn exceeded(self, elapsed: Duration) -> ErrorObject {
        match self {
            Self::Connect(timeout) => timeout
                .exceeded()
                .expect("invariant: bounded ConnectTimeout produces deadline_exceeded")
                .to_error_object(),
            Self::ExplicitCallTimeout(millis) => {
                let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                let details = DeadlineExceededDetails {
                    limit: SettingLimit {
                        key: "timeout".to_owned(),
                        value: Value::from(millis),
                        layer: SettingsLayer::Run,
                        origin: Some(RunOrigin::Argument),
                    },
                    elapsed: elapsed_ms,
                    waited_for: WaitedFor::HELLO,
                    ended_by: None,
                    observed: None,
                };
                CallError::new(
                    &DEADLINE_EXCEEDED,
                    format!(
                        "Call `timeout` ({millis} ms) passed before the redirected Group member answered `hello`."
                    ),
                    &details,
                )
                .to_error_object()
            }
        }
    }
}

fn handshake_budget(
    connect_timeout: ConnectTimeout,
    params: &Value,
) -> (Option<Duration>, HandshakeLimit) {
    let explicit_ms = params
        .get("timeout")
        .and_then(Value::as_u64)
        .filter(|&ms| ms >= 1);
    match (connect_timeout.remaining(), explicit_ms) {
        (Some(connect), Some(ms)) => {
            let explicit = Duration::from_millis(ms);
            if explicit < connect {
                (Some(explicit), HandshakeLimit::ExplicitCallTimeout(ms))
            } else {
                (Some(connect), HandshakeLimit::Connect(connect_timeout))
            }
        }
        (Some(connect), None) => (Some(connect), HandshakeLimit::Connect(connect_timeout)),
        (None, Some(ms)) => (
            Some(Duration::from_millis(ms)),
            HandshakeLimit::ExplicitCallTimeout(ms),
        ),
        (None, None) => (None, HandshakeLimit::Connect(connect_timeout)),
    }
}

/// Upper bound for local `timeout_at` deadlines (~397 days in ms), matching
/// `goodfetch_rpc_client::deadline::MAX_LOCAL_DEADLINE_MS` to avoid `Instant`
/// overflow panics on huge explicit `timeout` values.
const MAX_LOCAL_DEADLINE_MS: u64 = 1u64 << 35;

#[expect(
    clippy::disallowed_methods,
    reason = "computes bounded local handshake deadline on the active Tokio clock (ADRs 0055, 0059)"
)]
fn bounded_deadline(budget: Duration) -> Option<(Duration, tokio::time::Instant)> {
    let ms = u64::try_from(budget.as_millis()).ok()?;
    if ms > MAX_LOCAL_DEADLINE_MS {
        return None;
    }
    tokio::time::Instant::now()
        .checked_add(budget)
        .map(|at| (budget, at))
}

/// Opens a temporary WebSocket to `advertise_url`, wraps it in [`Link`]
/// reusing `interrupts`, and completes `hello` within the clamped handshake
/// budget. On failure, returns the terminal [`Answer`] alongside `interrupts`
/// so the caller restores signal handling on the primary link.
pub(super) async fn open_redirected_link(
    cfg: &DaemonRedirectConfig,
    mut interrupts: Interrupts,
    advertise_url: &str,
    original_error: &ErrorObject,
    call_params: &Value,
) -> Result<Link, Box<(Answer, Interrupts)>> {
    let (budget, limit) = handshake_budget(cfg.connect_timeout, call_params);
    let deadline = budget.and_then(bounded_deadline);

    let dial = async {
        open_advertise_websocket(advertise_url, cfg.ca_file.clone())
            .await
            .map_err(|err| match err {
                AdvertiseDialError::InvalidUrl => original_error.clone(),
                AdvertiseDialError::Io(io_err) => unreachable(
                    format!("The Group member at {advertise_url} did not answer: {io_err}."),
                    "Check that the target Group member is running and reachable, then run the command again.",
                ),
            })
    };

    let (read, writer) = if let Some((dur, at)) = deadline {
        tokio::select! {
            biased;
            interrupt = interrupts.next() => {
                return Err(Box::new((Answer::Interrupted(interrupt), interrupts)));
            }
            outcome = tokio::time::timeout_at(at, dial) => match outcome {
                Ok(Ok(pair)) => pair,
                Ok(Err(error)) => return Err(Box::new((Answer::Error(error), interrupts))),
                Err(_) => return Err(Box::new((Answer::Error(limit.exceeded(dur)), interrupts))),
            },
        }
    } else {
        tokio::select! {
            biased;
            interrupt = interrupts.next() => {
                return Err(Box::new((Answer::Interrupted(interrupt), interrupts)));
            }
            outcome = dial => match outcome {
                Ok(pair) => pair,
                Err(error) => return Err(Box::new((Answer::Error(error), interrupts))),
            },
        }
    };

    let mut link = Link::from_halves(Box::new(read), Box::new(writer), interrupts);
    let greeted = if let Some((dur, at)) = deadline {
        let Ok(outcome) =
            tokio::time::timeout_at(at, link.hello_with_id(REDIRECT_HELLO_ID, &cfg.hello)).await
        else {
            link.close().await;
            return Err(Box::new((
                Answer::Error(limit.exceeded(dur)),
                link.take_interrupts(),
            )));
        };
        outcome
    } else {
        link.hello_with_id(REDIRECT_HELLO_ID, &cfg.hello).await
    };

    match greeted {
        Ok(()) => Ok(link),
        Err(Opening::Interrupted(interrupt)) => {
            link.close().await;
            Err(Box::new((
                Answer::Interrupted(interrupt),
                link.take_interrupts(),
            )))
        }
        Err(Opening::Refused(error) | Opening::HandOver(error)) => {
            link.close().await;
            Err(Box::new((Answer::Error(error), link.take_interrupts())))
        }
        Err(Opening::Gone | Opening::Unreachable) => {
            link.close().await;
            Err(Box::new((
                Answer::Error(connection_lost_at(&advertise_url, HELLO)),
                link.take_interrupts(),
            )))
        }
    }
}
