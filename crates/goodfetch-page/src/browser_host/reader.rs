//! Inbound reader, outbound writer task, mirrored notifications, cache RPC
//! bridge, and reverse handler dispatch for one Browser host link.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CONSENT_WALL_NOTIFICATION;
use goodfetch_engine::EngineContext;
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::blocking_off::BLOCKING_OFF_LEARNED_NOTIFICATION;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::framing::{Frame, Framer, Incoming, MAX_MESSAGE_BYTES, decode};
use goodfetch_engine::known_certificates::{
    CERT_CHANGED_NOTIFICATION, CERT_PINNED_NOTIFICATION, KeyHash, KnownCertificates, Pinned,
};
use goodfetch_engine::lease::{ATTACH_CUT_NOTIFICATION, AttachCutNotice};
use goodfetch_engine::response_cache::remote::{
    RemoteCacheScope, handle_remote_request, is_cache_method,
};
use goodfetch_engine::response_cache::{Bounds, DomainList, WallAllowance};
use goodfetch_engine::run_files::DOWNLOAD_STARTED_NOTIFICATION;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::{RUN_TRACE_NOTIFICATION, RunTrace};
use goodfetch_engine::runs::{
    HUMAN_PAUSE_ENDED_NOTIFICATION, HUMAN_PAUSE_STARTED_NOTIFICATION, RUN_WARNING_NOTIFICATION,
    ReportWarnings,
};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::wire;
use goodfetch_protocol::audit::{Actor, CERTIFICATE_PINNED};
use goodfetch_protocol::connection::{CANCEL, CancelParams};
use goodfetch_protocol::events::EVENTS;
use goodfetch_protocol::jsonrpc::{
    ErrorObject, ErrorResponse, META, ProtocolFailure, RequestId, Version,
};
use goodfetch_protocol::page::CHUNK;
use goodfetch_protocol::page::dialog::DIALOG_HANDLE;
use goodfetch_protocol::page::locator_handler::LOCATOR_HANDLER_HANDLE;
use goodfetch_protocol::page::recovery::SESSION_LOGIN_HANDLE;
use goodfetch_protocol::page::route::ROUTE_HANDLE;
use goodfetch_protocol::run::{HumanPause, RunId, RunWarning};
use goodfetch_protocol::settings::CONSENT_DOMAINS;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::calls::{CallsMap, Outbound, ReverseCancelMap, TransportGeneration};
use super::{BrowserHostLink, CALLER, MAX_MIRRORED_PAUSES_PER_LINK, READ_CHUNK, RemoteSessions};

/// The reader of one Browser host link: what it hands each incoming
/// reply, `$/events` batch, Run trace line, mirrored warning/pause/wall,
/// learned blocking-off domain, cert pin report, cache RPC, and reverse
/// handler request to.
pub(super) struct LinkReader {
    pub(super) link_id: u64,
    pub(super) generation: TransportGeneration,
    pub(super) run_identity: RunIdentity,
    pub(super) calls: CallsMap,
    pub(super) reverse_cancels: ReverseCancelMap,
    pub(super) outgoing: mpsc::Sender<Outbound>,
    pub(super) remote: Arc<RemoteSessions>,
    pub(super) link: std::sync::Weak<BrowserHostLink>,
    pub(super) link_shutdown: CancellationToken,
    pub(super) tasks: TaskStarter,
    pub(super) run_trace: RunTrace,
    pub(super) known_certificates: KnownCertificates,
    pub(super) audit: AuditLog,
    pub(super) warnings: ReportWarnings,
    pub(super) engine: EngineContext,
    pub(super) clock: Clock,
}

pub(super) fn spawn_writer(
    owner: &TaskOwner,
    mut writer: goodfetch_engine::transport::ConnectionWriter,
    mut outgoing_rx: mpsc::Receiver<Outbound>,
    shutdown: CancellationToken,
    generation: TransportGeneration,
    calls: CallsMap,
) {
    owner.spawn(async move {
        let mut failed_id = None;
        loop {
            let item = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                item = outgoing_rx.recv() => match item {
                    Some(item) => item,
                    None => break,
                },
            };
            let (request_id, bytes) = match item {
                Outbound::Bytes(bytes) => (None, bytes),
                Outbound::Request { id, bytes } => {
                    let should_send = {
                        let mut guard = calls.lock();
                        if let Some(entry) = guard.pending.get_mut(&id)
                            && entry.generation == generation
                        {
                            entry.sent = true;
                            true
                        } else {
                            false
                        }
                    };
                    if !should_send {
                        continue;
                    }
                    (Some(id), bytes)
                }
            };
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                failed_id = request_id;
                break;
            }
        }
        // Close the receiver before cleaning unsent entries so any concurrent
        // `enqueue_call` either failed `try_send` itself or is visible here.
        drop(outgoing_rx);
        calls
            .lock()
            .clear_unsent_for_generation(generation, failed_id.as_ref());
        let _ = writer.shutdown().await;
    });
}

impl LinkReader {
    /// Reads `reader` on the link's tasks until `shutdown` or the end of
    /// the connection, dispatching each line it frames.
    pub(super) fn spawn(
        self,
        mut reader: goodfetch_engine::transport::ConnectionReader,
        shutdown: CancellationToken,
    ) {
        let tasks = self.tasks.clone();
        tasks.spawn(async move {
            let mut framer = Framer::new(MAX_MESSAGE_BYTES);
            let mut buf = vec![0_u8; READ_CHUNK];
            let mut decoded = Vec::new();
            let mut unexpected_eof = false;
            loop {
                let outcome = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    read = reader.read(&mut buf) => read,
                };
                match outcome {
                    Ok(0) | Err(_) => {
                        decoded.extend(framer.finish());
                        for frame in decoded.drain(..) {
                            match frame {
                                Frame::Line(bytes) => self.dispatch(bytes).await,
                                Frame::TooLarge => {
                                    tracing::warn!(
                                        link_id = self.link_id,
                                        max_bytes = MAX_MESSAGE_BYTES,
                                        "dropped oversized JSON-RPC frame from Browser host"
                                    );
                                }
                            }
                        }
                        unexpected_eof = !shutdown.is_cancelled();
                        break;
                    }
                    Ok(read) => {
                        framer.feed(&buf[..read], &mut decoded);
                        for frame in decoded.drain(..) {
                            match frame {
                                Frame::Line(bytes) => self.dispatch(bytes).await,
                                Frame::TooLarge => {
                                    tracing::warn!(
                                        link_id = self.link_id,
                                        max_bytes = MAX_MESSAGE_BYTES,
                                        "dropped oversized JSON-RPC frame from Browser host"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            let detached = {
                let mut calls = self.calls.lock();
                calls.clear_generation(self.generation);
                if unexpected_eof {
                    calls.detach_generation(self.generation)
                } else {
                    None
                }
            };
            if let Some(previous) = detached {
                previous.transport_shutdown.cancel();
            }
            {
                let mut cancels = self.reverse_cancels.lock();
                let mut to_cancel = Vec::new();
                cancels.retain(|(generation, _), token| {
                    if *generation == self.generation {
                        to_cancel.push(token.clone());
                        false
                    } else {
                        true
                    }
                });
                drop(cancels);
                for cancel in to_cancel {
                    cancel.cancel();
                }
            }
            if unexpected_eof && let Some(link) = self.link.upgrade() {
                link.on_transport_lost(self.generation, &self.remote).await;
            }
        });
    }

    pub(super) async fn dispatch(&self, bytes: Vec<u8>) {
        let Ok(incoming) = decode(bytes) else {
            return;
        };
        match incoming {
            Incoming::Reply { id, answer } => {
                let tx = {
                    let mut calls = self.calls.lock();
                    if let std::collections::btree_map::Entry::Occupied(entry) =
                        calls.pending.entry(id)
                        && entry.get().generation == self.generation
                    {
                        Some(entry.remove().reply)
                    } else {
                        None
                    }
                };
                if let Some(tx) = tx {
                    let _ = tx.send(answer);
                }
            }
            Incoming::Notification(notification) => {
                self.dispatch_notification(&notification).await;
            }
            Incoming::Request { id, call } => {
                if is_cache_method(call.method()) {
                    self.dispatch_cache_request(id, &call);
                } else {
                    self.dispatch_handler_request(id, &call);
                }
            }
        }
    }

    async fn dispatch_notification(&self, notification: &goodfetch_engine::framing::Call) {
        let method = notification.method();
        if method == EVENTS {
            self.dispatch_events_notification(notification.params())
                .await;
        } else if method == CHUNK {
            self.dispatch_chunk_notification(notification.params())
                .await;
        } else if method == DOWNLOAD_STARTED_NOTIFICATION {
            self.dispatch_download_started(notification.params());
        } else if method == CANCEL
            && let Some(raw) = notification.params()
            && let Ok(CancelParams { id }) = serde_json::from_str::<CancelParams>(raw)
        {
            if let Some(token) = self.reverse_cancels.lock().remove(&(self.generation, id)) {
                token.cancel();
            }
        } else if method == RUN_TRACE_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(file) = entry.get("file").and_then(Value::as_str)
            && let Some(line) = entry.get("line").and_then(Value::as_str)
        {
            let translated = self.remote.translate_trace_line(self.link_id, line);
            let _ = self
                .run_trace
                .append_mirrored(file, translated.into_bytes())
                .await;
        } else if method == RUN_WARNING_NOTIFICATION
            && let Some(raw) = notification.params()
        {
            self.handle_run_warning_notification(raw).await;
        } else if method == HUMAN_PAUSE_STARTED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
        {
            self.handle_mirrored_pause_started(&entry);
        } else if method == HUMAN_PAUSE_ENDED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(pause_id) = entry.get("pause_id").and_then(Value::as_u64)
        {
            if let Some(link) = self.link.upgrade() {
                let removed = {
                    let calls = link.calls.lock();
                    if !link.shutdown.is_cancelled() && calls.is_generation_ready(self.generation) {
                        link.mirrored_pauses.lock().remove(&pause_id)
                    } else {
                        None
                    }
                };
                drop(removed);
            }
        } else if method == CONSENT_WALL_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(domain) = entry.get("domain").and_then(Value::as_str)
        {
            let _ = self
                .engine
                .run_index()
                .record_consent_wall(&self.run_identity, domain.to_owned())
                .await;
        } else if method == BLOCKING_OFF_LEARNED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(domain) = entry.get("domain").and_then(Value::as_str)
        {
            self.remote.record_blocking_off_learned(
                self.run_identity.id(),
                domain,
                self.link_id,
                &self.tasks,
            );
        } else if method == CERT_PINNED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
        {
            self.record_mirrored_pin(&entry).await;
        } else if method == CERT_CHANGED_NOTIFICATION
            && let Some(raw) = notification.params()
            && let Ok(entry) = serde_json::from_str::<Value>(raw)
        {
            self.record_mirrored_change(&entry).await;
        } else if method == ATTACH_CUT_NOTIFICATION
            && let Some(raw) = notification.params()
        {
            self.handle_attach_cut_notification(raw).await;
        }
    }

    async fn handle_run_warning_notification(&self, raw: &str) {
        if let Ok(entry) = serde_json::from_str::<Value>(raw)
            && let Some(warning_val) = entry.get("warning")
            && let Ok(mut warning) = serde_json::from_value::<RunWarning>(warning_val.clone())
        {
            let once = entry.get("once").and_then(Value::as_bool).unwrap_or(false);
            self.remote
                .translate_run_warning(self.link_id, &mut warning);
            if once {
                let _ = self.warnings.warn_once(warning).await;
            } else {
                let _ = self.warnings.warn(warning).await;
            }
        }
    }

    async fn handle_attach_cut_notification(&self, raw: &str) {
        if let Ok(notice) = serde_json::from_str::<AttachCutNotice>(raw)
            && let Some(link) = self.link.upgrade()
        {
            let remote_eid = notice.cdp_endpoint_id.clone();
            let local_eid =
                self.remote
                    .try_translate_remote_lend(self.link_id, self.generation, &remote_eid);
            link.handle_attach_cut(self.generation, remote_eid, local_eid, notice)
                .await;
        }
    }

    async fn dispatch_events_notification(&self, raw: Option<&str>) {
        let Some(raw) = raw else {
            return;
        };
        let Ok(batch) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(id_val) = batch.get("id") else {
            return;
        };
        let Ok(id) = serde_json::from_value::<RequestId>(id_val.clone()) else {
            return;
        };
        let Some(events) = batch.get("events").and_then(Value::as_array) else {
            return;
        };
        let sender = self
            .calls
            .lock()
            .streams
            .get(&id)
            .filter(|(generation, _)| *generation == self.generation)
            .map(|(_, tx)| tx.clone());
        if let Some(sender) = sender {
            let _ = sender.send(events.clone()).await;
        }
    }

    async fn dispatch_chunk_notification(&self, raw: Option<&str>) {
        let Some(raw) = raw else {
            return;
        };
        let Ok(chunk) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(id_val) = chunk.get("id") else {
            return;
        };
        let Ok(id) = serde_json::from_value::<RequestId>(id_val.clone()) else {
            return;
        };
        let Some(data_b64) = chunk.get("data").and_then(Value::as_str) else {
            return;
        };
        let Ok(bytes) = data_encoding::BASE64.decode(data_b64.as_bytes()) else {
            return;
        };
        let sender = self
            .calls
            .lock()
            .chunks
            .get(&id)
            .filter(|(generation, _)| *generation == self.generation)
            .map(|(_, tx)| tx.clone());
        if let Some(sender) = sender {
            let _ = sender.send(bytes).await;
        }
    }

    fn dispatch_download_started(&self, raw: Option<&str>) {
        let Some(raw) = raw else {
            return;
        };
        let Ok(entry) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(remote_download_id) = entry
            .get("download_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let Some(url) = entry.get("url").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };
        let Some(suggested_filename) = entry
            .get("suggested_filename")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let Some(link) = self.link.upgrade() else {
            return;
        };
        // Reject unready, offline, shutting-down, or stale-generation frames
        // before locking `remote.state` (drop `link.calls` first so lock order
        // stays `remote.state -> link.calls`, never reverse). Omit
        // `tracker.is_closed()` so teardown-window frames during
        // `finish_and_close` still register and drain cleanly.
        let ready = !link.shutdown.is_cancelled()
            && !link.tracker.is_offline()
            && link.calls.lock().is_generation_ready(self.generation);
        if !ready {
            return;
        }
        let remote_page_id = entry.get("page_id").and_then(Value::as_str);
        let _ = self.remote.start_download_replication(
            &link,
            self.generation,
            remote_download_id,
            remote_page_id,
            url,
            suggested_filename,
        );
    }

    fn handle_mirrored_pause_started(&self, entry: &Value) {
        let Some(pause_id) = entry.get("pause_id").and_then(Value::as_u64) else {
            return;
        };
        let Some(pause_val) = entry.get("pause") else {
            return;
        };
        let Ok(mut pause) = serde_json::from_value::<HumanPause>(pause_val.clone()) else {
            return;
        };
        self.remote.translate_human_pause(self.link_id, &mut pause);
        if let Some(link) = self.link.upgrade() {
            let replaced = {
                let calls = link.calls.lock();
                if !link.shutdown.is_cancelled()
                    && !link.tracker.is_closed()
                    && calls.is_generation_ready(self.generation)
                {
                    let mut pauses = link.mirrored_pauses.lock();
                    if pauses.contains_key(&pause_id) || pauses.len() < MAX_MIRRORED_PAUSES_PER_LINK
                    {
                        let held = link.progress.pause(pause);
                        pauses.insert(pause_id, held)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            drop(replaced);
        }
    }

    fn dispatch_cache_request(&self, id: RequestId, call: &goodfetch_engine::framing::Call) {
        let method = call.method().to_owned();
        let params: Value = call
            .params()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_else(|| json!({}));
        let engine = self.engine.clone();
        let remote = Arc::clone(&self.remote);
        let link_id = self.link_id;
        let reply_outgoing = self.outgoing.clone();
        let (own_session, allowed_saved_identity) = match self.link.upgrade() {
            Some(link) => (
                link.session_id.lock().clone(),
                link.allowed_saved_identity.lock().clone(),
            ),
            None => (None, None),
        };
        let resolved = self.run_identity.settings().map(RunSettings::resolved);
        let scope = RemoteCacheScope {
            run_id: self.run_identity.id().clone(),
            person: CALLER.to_owned(),
            bounds: resolved.map(Bounds::of).unwrap_or_default(),
            allowance: resolved.map(WallAllowance::of).unwrap_or_default(),
            consent: resolved
                .map(|r| DomainList::of(r.value(&CONSENT_DOMAINS)))
                .unwrap_or_default(),
            allowed_saved_identity,
        };
        self.tasks.spawn(async move {
            let reply =
                handle_remote_request(engine.response_cache(), &scope, &method, params, |sid| {
                    remote.translate_session_for_cache(link_id, own_session.as_ref(), sid)
                })
                .await;
            let response_line = match reply {
                Some(value) => wire::success_line(&id, &value).ok(),
                None => Some(wire::line(&ErrorResponse {
                    jsonrpc: Version,
                    id: Some(id),
                    error: ErrorObject {
                        code: ProtocolFailure::InternalError.code(),
                        message: format!("Browser host cache request `{method}` failed"),
                        data: goodfetch_protocol::jsonrpc::ErrorData {
                            code: ProtocolFailure::InternalError.name().to_owned(),
                            retryable: false,
                            details: Map::new(),
                        },
                    },
                })),
            };
            if let Some(bytes) = response_line {
                let _ = reply_outgoing.send(Outbound::Bytes(bytes)).await;
            }
        });
    }

    fn parse_mirrored_cert<'a>(
        &self,
        entry: &'a Value,
        time_field: &str,
    ) -> Option<(&'a str, &'a str, KeyHash, Option<RunId>, jiff::Timestamp)> {
        let person = entry
            .get("person")
            .and_then(Value::as_str)
            .unwrap_or(CALLER);
        let host = entry.get("host").and_then(Value::as_str)?;
        let spki = entry.get("spki_sha256").and_then(Value::as_str)?;
        let key = KeyHash::from_text(spki)?;
        let run_id = entry
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|raw| RunId::parse(raw).ok());
        let at = entry
            .get(time_field)
            .and_then(Value::as_str)
            .and_then(|raw| raw.parse::<jiff::Timestamp>().ok())
            .unwrap_or_else(|| self.clock.timestamp());
        Some((person, host, key, run_id, at))
    }

    async fn record_mirrored_pin(&self, entry: &Value) {
        let Some((person, host, key, run_id, pinned_at)) =
            self.parse_mirrored_cert(entry, "pinned_at")
        else {
            return;
        };
        if let Ok(Pinned::First) = self
            .known_certificates
            .pin(person, host, &key, run_id.as_ref(), pinned_at)
            .await
        {
            let origin = Origin {
                actor: Actor::Engine,
                surface: None,
                run_id,
                layer: None,
            };
            let _ = self
                .audit
                .record(
                    &origin,
                    &CERTIFICATE_PINNED,
                    json!({
                        "host": host,
                        "spki_sha256": key.to_string(),
                        "via": "browser_host",
                    }),
                    pinned_at,
                )
                .await;
        }
    }

    async fn record_mirrored_change(&self, entry: &Value) {
        let Some((person, host, key, run_id, seen_at)) = self.parse_mirrored_cert(entry, "seen_at")
        else {
            return;
        };
        let _ = self
            .known_certificates
            .record_change(person, host, &key, run_id.as_ref(), seen_at)
            .await;
    }

    fn dispatch_handler_request(&self, id: RequestId, call: &goodfetch_engine::framing::Call) {
        let Some(handler_req) = handler_request_for_method(call.method()) else {
            return;
        };
        let mut params: Value = call
            .params()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_else(|| json!({}));
        if let Value::Object(obj) = &mut params {
            obj.remove(META);
        }
        let Some(remote_call_id) = params
            .get("id")
            .cloned()
            .and_then(|v| serde_json::from_value::<RequestId>(v).ok())
        else {
            return;
        };
        let Some((local_call_id, client)) = self
            .calls
            .lock()
            .handler_calls
            .get(&remote_call_id)
            .filter(|(generation, _, _)| *generation == self.generation)
            .map(|(_, local_id, client)| (local_id.clone(), client.clone()))
        else {
            return;
        };
        if let Some(link) = self.link.upgrade() {
            self.remote.translate_handler_params(&link, &mut params);
        }
        if let Value::Object(obj) = &mut params {
            obj.insert(
                "id".to_owned(),
                serde_json::to_value(&local_call_id).expect("invariant: RequestId encodes as JSON"),
            );
        }
        let generation = self.generation;
        let cancel = CancellationToken::new();
        self.reverse_cancels
            .lock()
            .insert((generation, id.clone()), cancel.clone());
        let reverse_cancels = Arc::clone(&self.reverse_cancels);
        let reply_outgoing = self.outgoing.clone();
        let link_shutdown = self.link_shutdown.clone();
        self.tasks.spawn(async move {
            let response_line = tokio::select! {
                biased;
                () = link_shutdown.cancelled() => None,
                send_res = client.send::<Value>(handler_req, &params) => match send_res {
                    Ok(mut sent) => {
                        let answer = tokio::select! {
                            biased;
                            () = link_shutdown.cancelled() => {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(50),
                                    sent.cancel(),
                                )
                                .await;
                                None
                            }
                            answer = sent.answer() => Some(answer),
                            () = cancel.cancelled() => {
                                tokio::select! {
                                    biased;
                                    () = link_shutdown.cancelled() => {
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(50),
                                            sent.cancel(),
                                        )
                                        .await;
                                        None
                                    }
                                    () = sent.cancel() => {
                                        tokio::select! {
                                            biased;
                                            () = link_shutdown.cancelled() => None,
                                            answer = sent.answer() => Some(answer),
                                        }
                                    }
                                }
                            }
                        };
                        answer.and_then(|a| encode_handler_reply(&id, a))
                    }
                    Err(_) => None,
                },
            };
            reverse_cancels.lock().remove(&(generation, id));
            if let Some(bytes) = response_line {
                let _ = reply_outgoing.send(Outbound::Bytes(bytes)).await;
            }
        });
    }
}

fn handler_request_for_method(
    method: &str,
) -> Option<&'static goodfetch_protocol::catalog::HandlerRequest> {
    if method == ROUTE_HANDLE.name {
        Some(&ROUTE_HANDLE)
    } else if method == DIALOG_HANDLE.name {
        Some(&DIALOG_HANDLE)
    } else if method == LOCATOR_HANDLER_HANDLE.name {
        Some(&LOCATOR_HANDLER_HANDLE)
    } else if method == SESSION_LOGIN_HANDLE.name {
        Some(&SESSION_LOGIN_HANDLE)
    } else {
        None
    }
}

fn encode_handler_reply(
    id: &RequestId,
    answer: Result<Value, goodfetch_engine::client::ClientRequestError>,
) -> Option<Vec<u8>> {
    match answer {
        Ok(result) => wire::success_line(id, &result).ok(),
        Err(goodfetch_engine::client::ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => Some(wire::line(&ErrorResponse {
            jsonrpc: Version,
            id: Some(id.clone()),
            error: ErrorObject {
                code: goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class(),
                message,
                data: goodfetch_protocol::jsonrpc::ErrorData {
                    code,
                    retryable,
                    details,
                },
            },
        })),
        Err(_) => Some(wire::line(&ErrorResponse {
            jsonrpc: Version,
            id: Some(id.clone()),
            error: ErrorObject {
                code: ProtocolFailure::InternalError.code(),
                message: "the program connection ended before answering the handler".to_owned(),
                data: goodfetch_protocol::jsonrpc::ErrorData {
                    code: ProtocolFailure::InternalError.name().to_owned(),
                    retryable: false,
                    details: Map::new(),
                },
            },
        })),
    }
}
