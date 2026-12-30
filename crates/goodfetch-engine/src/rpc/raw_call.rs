//! A raw call's line in its Run's trace (ADR 0099, G8): a call a program
//! made through its SDK's raw `call`, whose `_meta` marks it raw, is
//! written to the trace of the Run it names, by its Run ID, its Session or
//! its page, once it ends, with how it ended. Its handler runs under the
//! raw mark, so a request it sends on to the Run's owner is marked raw
//! too. A generated call never comes here: its answer is not wrapped, and
//! it pays nothing for the mark.

use std::sync::Arc;

use goodfetch_protocol::run::RunId;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{cancelled_by_client, resolve_settled_cancel};
use crate::call_error::CallError;
use crate::composition::params::CallTargetKind;
use crate::composition::{Answered, Closing, ConnectionContext, GuardAnswer, RunOfCall};
use crate::run_trace::RawCallLine;
use crate::runs;
use crate::trace::{self, RawMark};

/// What a raw call names its Run by, taken from its params before its
/// handler runs.
#[derive(Debug, Default)]
pub(super) struct Named {
    /// Its `run_id`.
    pub(super) run: Option<String>,
    /// Its `session_id`.
    pub(super) session: Option<String>,
    /// The page it names.
    pub(super) page: Option<String>,
    /// A secondary target handle ID (`route_id`, `dialog_id`,
    /// `cdp_session_id`, `cdp_endpoint_id`, or `file_chooser_id`).
    pub(super) target: Option<(CallTargetKind, String)>,
}

/// A raw call on its way: what its line in the Run trace needs once its
/// handler ends.
pub(super) struct RawCall {
    /// Its operation.
    pub(super) operation: &'static str,
    /// When it arrived.
    pub(super) arrived_at: Timestamp,
    /// What it names its Run by.
    pub(super) named: Named,
    /// Its Connection's handles, whose Runs hold the Run.
    pub(super) connection: Arc<ConnectionContext>,
    /// What finds the Run a call names by a page or a Session.
    pub(super) runs_of_calls: Arc<[Arc<dyn RunOfCall>]>,
    /// Its cancellation, when its operation is cancellable: a cancelled
    /// raw call is written as one.
    pub(super) cancelled: Option<CancellationToken>,
    /// Whether the call settles its own cancellation before returning instead
    /// of being dropped immediately on `cancelled`.
    pub(super) settles_cancellation: bool,
    /// Connection-closing error resolver when the call is cancelled by shutdown.
    pub(super) closing: Option<Closing>,
}

impl RawCall {
    /// `answer`, its handler's, run under the raw mark and written to its
    /// Run's trace once it ends. The Run is found before the handler runs,
    /// so a call that closes its page is still written; a call that ends
    /// its own Run, or waits for its end, is written by that end, before
    /// the trace closes, when it reaches the Run's registry before that end
    /// is decided; a call that names no live Run is not written.
    pub(super) fn recorded(self, answer: GuardAnswer) -> GuardAnswer {
        Box::pin(async move {
            let line = match self.run().await {
                Some(run) => match run.trace.calls().await {
                    Ok(log) => Some(Arc::new(RawCallLine::new(
                        run.identity.id().clone(),
                        log,
                        self.operation,
                        self.arrived_at,
                    ))),
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            operation = self.operation,
                            "a raw call is not in the Run trace"
                        );
                        None
                    }
                },
                None => None,
            };
            let handler = trace::raw_call(
                RawMark::with_meta(line.clone(), self.operation, self.arrived_at),
                answer,
            );
            let answered = match &self.cancelled {
                Some(token) if self.settles_cancellation => {
                    resolve_settled_cancel(handler.await, token, self.closing.as_ref())
                }
                Some(token) => tokio::select! {
                    biased;
                    answered = handler => answered,
                    () = token.cancelled() => Err(self
                        .closing
                        .as_ref()
                        .and_then(Closing::error)
                        .unwrap_or_else(cancelled_by_client)),
                },
                None => handler.await,
            };
            if let Some(line) = line {
                line.write_flushed(answered.as_ref().map(drop).map_err(CallError::code))
                    .await;
            } else if let Ok(ref ok) = answered {
                self.record_started(ok).await;
            }
            answered
        })
    }

    /// Records a raw call that started a Run (such as `run.start`, with either
    /// an explicit `run_id` or one generated by the handler) once the Run is
    /// live and before the reply goes to the Client (ADR 0099, issue 3183).
    async fn record_started(&self, ok: &Answered) {
        let run_id = self
            .named
            .run
            .as_deref()
            .and_then(|run| RunId::parse(run).ok())
            .or_else(|| started_run_id(ok.as_bytes()));
        let Some(run_id) = run_id else {
            return;
        };
        let Ok(run) = self.connection.runs.live(run_id).await else {
            return;
        };
        match run.trace.calls().await {
            Ok(log) => {
                log.write_flushed(self.operation, self.arrived_at, Ok(()))
                    .await;
            }
            Err(error) => tracing::warn!(
                %error,
                operation = self.operation,
                "a raw call is not in the Run trace"
            ),
        }
    }

    /// The parts of the live Run it names: by its Run ID, else its
    /// Session's, else its page's.
    async fn run(&self) -> Option<runs::RunParts> {
        find_live_run(&self.connection, &self.runs_of_calls, &self.named).await
    }
}

/// Records a raw call refused before its handler (such as invalid `_meta`,
/// `not_in_product`, reach refusal, or `too_many_calls`) in the trace of the
/// live Run it names (ADR 0099, issue 3183). Generated calls return on the
/// fast path with no JSON parse or counted work.
pub(super) async fn record_refused(
    operation: &str,
    params: &str,
    error_code: &str,
    connection: &Arc<ConnectionContext>,
    runs_of_calls: &[Arc<dyn RunOfCall>],
) {
    if !params.contains("raw") && !params.contains("\\u") {
        return;
    }
    let Some(named) = probe_raw_refused(params) else {
        return;
    };
    let Some(run) = find_live_run(connection, runs_of_calls, &named).await else {
        return;
    };
    match run.trace.calls().await {
        Ok(log) => {
            log.write_flushed(
                operation,
                connection.engine.clock().timestamp(),
                Err(error_code),
            )
            .await;
        }
        Err(error) => tracing::warn!(
            %error,
            operation,
            "a refused raw call is not in the Run trace"
        ),
    }
}

async fn find_live_run(
    connection: &Arc<ConnectionContext>,
    runs_of_calls: &[Arc<dyn RunOfCall>],
    named: &Named,
) -> Option<runs::RunParts> {
    let run_id = match &named.run {
        Some(run) => RunId::parse(run).ok()?,
        None => run_of_call(runs_of_calls, named).await?,
    };
    connection.runs.live(run_id).await.ok()
}

pub(super) async fn run_of_call(
    runs_of_calls: &[Arc<dyn RunOfCall>],
    named: &Named,
) -> Option<RunId> {
    run_and_page_of_call(runs_of_calls, named)
        .await
        .map(|(run_id, _)| run_id)
}

/// Resolves the owning [`RunId`] (and optional resolved `page_id` when found
/// via a secondary handle ID) from `named`.
pub(super) async fn run_and_page_of_call(
    runs_of_calls: &[Arc<dyn RunOfCall>],
    named: &Named,
) -> Option<(RunId, Option<String>)> {
    if let Some(session) = &named.session {
        return runs_of_calls
            .iter()
            .find_map(|runs| runs.session_run(session))
            .map(|run_id| (run_id, None));
    }
    if let Some(page) = &named.page {
        for runs in runs_of_calls {
            if let Some(run_id) = runs.page_run(page).await {
                return Some((run_id, None));
            }
        }
        return None;
    }
    let (kind, id) = named.target.as_ref()?;
    if *kind == CallTargetKind::Download {
        return goodfetch_protocol::download::DownloadId(id.clone())
            .split()
            .map(|(run_id, _)| (run_id, None));
    }
    let target = kind.with_id(id);
    for runs in runs_of_calls {
        if let Some(found) = runs.target_run(target).await {
            return Some(found);
        }
    }
    None
}

fn started_run_id(line: &[u8]) -> Option<RunId> {
    #[derive(Deserialize)]
    struct Response {
        result: Option<ResultField>,
    }
    #[derive(Deserialize)]
    struct ResultField {
        run_id: Option<String>,
    }
    let parsed: Response = serde_json::from_slice(line).ok()?;
    RunId::parse(parsed.result?.run_id?.as_str()).ok()
}

fn probe_raw_refused(params: &str) -> Option<Named> {
    #[derive(Deserialize)]
    struct Probe {
        #[serde(rename = "_meta")]
        meta: Option<Value>,
        run_id: Option<Value>,
        session_id: Option<Value>,
        page_id: Option<Value>,
        locator: Option<LocatorProbe>,
        route_id: Option<Value>,
        dialog_id: Option<Value>,
        cdp_session_id: Option<Value>,
        cdp_endpoint_id: Option<Value>,
        file_chooser_id: Option<Value>,
        download_id: Option<Value>,
    }
    #[derive(Deserialize)]
    struct LocatorProbe {
        page_id: Option<Value>,
    }
    let probe: Probe = serde_json::from_str(params).ok()?;
    let is_raw = probe
        .meta
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("raw"))
        .and_then(Value::as_bool)
        == Some(true);
    if !is_raw {
        return None;
    }
    let string_of = |value: Option<Value>| value.and_then(|v| v.as_str().map(str::to_owned));
    let target = string_of(probe.route_id)
        .map(|id| (CallTargetKind::Route, id))
        .or_else(|| string_of(probe.dialog_id).map(|id| (CallTargetKind::Dialog, id)))
        .or_else(|| string_of(probe.cdp_session_id).map(|id| (CallTargetKind::CdpSession, id)))
        .or_else(|| string_of(probe.cdp_endpoint_id).map(|id| (CallTargetKind::CdpEndpoint, id)))
        .or_else(|| string_of(probe.file_chooser_id).map(|id| (CallTargetKind::FileChooser, id)))
        .or_else(|| string_of(probe.download_id).map(|id| (CallTargetKind::Download, id)));
    Some(Named {
        run: string_of(probe.run_id),
        session: string_of(probe.session_id),
        page: string_of(probe.page_id)
            .or_else(|| probe.locator.and_then(|locator| string_of(locator.page_id))),
        target,
    })
}
