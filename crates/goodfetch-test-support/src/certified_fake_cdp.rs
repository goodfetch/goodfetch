//! A Certified stand-in for Chromium's `DevTools` Protocol (`CertifiedFakeCdp`,
//! spec `#4190`, `D5`): models CDP JSON-RPC wire framing (both NUL-delimited
//! `--remote-debugging-pipe` and WebSocket frames), flat session multiplexing,
//! target & browser-context lifecycle (`Target.*`), standard JSON-RPC error
//! codes, and transport disconnects without inventing fake JavaScript
//! evaluation.
//!
//! Its protocol semantics are certified by running one parameterized CDP
//! conformance suite identically against both `CertifiedFakeCdp` (`hermetic`)
//! and pinned real Chrome for Testing (`browser`) in `goodfetch-conformance`.
//!
//! Size: cohesive single-protocol CDP state machine and wire-framing dispatcher
//! (browser-level and flat-session command routing, Target/Page/Fetch/Network/Emulation
//! stubs, and NUL-delimited pipe framing).
use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::sync::mpsc;

use crate::facts::CHROME_FOR_TESTING_BUILD;

mod ws;
pub use ws::CertifiedFakeCdpWs;

/// Standard JSON-RPC parse error code.
const CODE_PARSE_ERROR: i64 = -32700;
/// Standard JSON-RPC method-not-found error code.
const CODE_METHOD_NOT_FOUND: i64 = -32601;
/// Standard JSON-RPC invalid-params error code.
const CODE_INVALID_PARAMS: i64 = -32602;
/// Chromium CDP server-error code for target/context refusals.
const CODE_SERVER_ERROR: i64 = -32000;
/// Chromium CDP session-not-found error code.
const CODE_SESSION_NOT_FOUND: i64 = -32001;

/// One command received by [`CertifiedFakeCdp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedCdpCommand {
    /// The JSON-RPC request ID, when present.
    pub id: Option<u64>,
    /// The CDP method name (e.g. `Target.createTarget`).
    pub method: String,
    /// The flat target session ID, when scoped to a session.
    pub session_id: Option<String>,
    /// The command's JSON `params` object.
    pub params: Value,
}

/// The protocol-level result of processing one incoming CDP JSON message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CdpExchange {
    /// Outgoing JSON-RPC messages (events and/or response) in wire order.
    pub messages: Vec<Value>,
    /// Whether the browser closes the transport after flushing `messages`
    /// (for example after `Browser.close`).
    pub close_transport: bool,
}

/// Action a transport-level [`CdpPipeHook`] returns for one incoming command.
#[derive(Clone, Debug)]
pub enum CdpPipeAction {
    /// Handle the command through [`CertifiedFakeCdp`]'s certified protocol
    /// engine as usual.
    Forward,
    /// Emit raw frames directly (for transport fault/flood tests) and
    /// optionally close the transport afterwards.
    Respond {
        /// Raw JSON messages (or pre-joined NUL frames) written to the pipe.
        messages: Vec<Value>,
        /// Close the pipe after sending `messages`.
        close_transport: bool,
    },
    /// Drop the pipe immediately without replying, simulating an abrupt
    /// browser crash / transport disconnect.
    Disconnect,
    /// Suppress the reply for this command without closing the pipe (for
    /// timeout or in-flight disconnect tests).
    Withhold,
}

/// Optional transport-level hook for pipe-backed tests (flooding events,
/// abrupt disconnects, command inspection) without faking JS evaluation.
pub type CdpPipeHook =
    Box<dyn FnMut(&RecordedCdpCommand, &mut CertifiedFakeCdp) -> CdpPipeAction + Send>;

#[derive(Clone, Debug)]
struct FakeTarget {
    target_id: String,
    target_type: String,
    title: String,
    url: String,
    attached_sessions: BTreeSet<String>,
    browser_context_id: String,
    frame_id: String,
    loader_id: String,
}

impl FakeTarget {
    fn info(&self) -> Value {
        json!({
            "targetId": self.target_id,
            "type": self.target_type,
            "title": self.title,
            "url": self.url,
            "attached": !self.attached_sessions.is_empty(),
            "canAccessOpener": false,
            "browserContextId": self.browser_context_id,
        })
    }
}

#[derive(Clone, Debug)]
struct FakeSession {
    target_id: String,
}

/// Stateful CDP protocol engine for [`CertifiedFakeCdp`].
///
/// Models wire framing, flat session multiplexing, target & browser-context
/// lifecycle, JSON-RPC error codes, and transport disconnects. Intentionally
/// performs no JavaScript evaluation.
#[derive(Debug)]
pub struct CertifiedFakeCdp {
    product: String,
    default_context_id: String,
    browser_contexts: BTreeSet<String>,
    targets: BTreeMap<String, FakeTarget>,
    sessions: BTreeMap<String, FakeSession>,
    discover_targets: bool,
    auto_attach: bool,
    next_target: u64,
    next_session: u64,
    next_context: u64,
    next_world: i64,
    received: Vec<RecordedCdpCommand>,
}

impl Default for CertifiedFakeCdp {
    fn default() -> Self {
        Self::new()
    }
}

impl CertifiedFakeCdp {
    /// Creates a fresh fake CDP server initialized with one default browser
    /// context and one `about:blank` page target, matching Chrome for Testing
    /// started with `about:blank`.
    #[must_use]
    pub fn new() -> Self {
        let default_context_id = "DEFAULT-CONTEXT-1".to_owned();
        let initial_target_id = "TARGET-1".to_owned();
        let mut targets = BTreeMap::new();
        targets.insert(
            initial_target_id.clone(),
            FakeTarget {
                target_id: initial_target_id.clone(),
                target_type: "page".to_owned(),
                title: String::new(),
                url: "about:blank".to_owned(),
                attached_sessions: BTreeSet::new(),
                browser_context_id: default_context_id.clone(),
                frame_id: initial_target_id,
                loader_id: "LOADER-1".to_owned(),
            },
        );
        Self {
            product: format!("Chrome/{CHROME_FOR_TESTING_BUILD}"),
            default_context_id,
            browser_contexts: BTreeSet::new(),
            targets,
            sessions: BTreeMap::new(),
            discover_targets: false,
            auto_attach: false,
            next_target: 2,
            next_session: 1,
            next_context: 1,
            next_world: 1,
            received: Vec::new(),
        }
    }

    /// Sets the `product` string reported by `Browser.getVersion`.
    #[must_use]
    pub fn with_product(mut self, product: impl Into<String>) -> Self {
        self.product = product.into();
        self
    }

    /// All commands processed so far, in receipt order.
    #[must_use]
    pub fn received(&self) -> &[RecordedCdpCommand] {
        &self.received
    }

    /// Main frame ID for an attached flat `session_id`, if any.
    #[must_use]
    pub fn frame_id_for_session(&self, session_id: &str) -> Option<&str> {
        let session = self.sessions.get(session_id)?;
        self.targets
            .get(&session.target_id)
            .map(|target| target.frame_id.as_str())
    }

    /// Starts a loopback WebSocket server backed by `self`, matching the
    /// transport of `chrome_for_testing_debugged`.
    ///
    /// # Errors
    ///
    /// When the loopback listener cannot bind.
    pub fn start_ws(self) -> io::Result<CertifiedFakeCdpWs> {
        CertifiedFakeCdpWs::start(self, None)
    }

    /// Starts a loopback WebSocket server backed by `self` with a
    /// transport-level [`CdpPipeHook`] (for flooding events, withholding
    /// frames, or forcing abrupt disconnects without faking JS evaluation).
    ///
    /// # Errors
    ///
    /// When the loopback listener cannot bind.
    pub fn start_ws_with_hook(self, hook: CdpPipeHook) -> io::Result<CertifiedFakeCdpWs> {
        CertifiedFakeCdpWs::start(self, Some(hook))
    }

    /// Starts a loopback WebSocket server that constructs a fresh
    /// [`CertifiedFakeCdp`] (and optional [`CdpPipeHook`]) per accepted
    /// browser connection, for multi-browser pool / recycle tests.
    ///
    /// # Errors
    ///
    /// When the loopback listener cannot bind.
    pub fn start_ws_factory<F>(factory: F) -> io::Result<CertifiedFakeCdpWs>
    where
        F: FnMut(usize) -> (Self, Option<CdpPipeHook>) + Send + 'static,
    {
        CertifiedFakeCdpWs::start_factory(factory)
    }

    /// Serves NUL-delimited CDP frames over `stream` until EOF, transport
    /// close, or `Browser.close`.
    pub async fn serve_pipe(self, stream: DuplexStream) -> Self {
        self.serve_pipe_with(stream, None, None).await
    }

    /// Serves NUL-delimited CDP frames over `stream` with an optional
    /// transport-level hook and control channel for pushing unsolicited events
    /// or forcing a disconnect.
    pub async fn serve_pipe_with(
        mut self,
        mut stream: DuplexStream,
        mut hook: Option<CdpPipeHook>,
        mut control: Option<mpsc::Receiver<PipeControlMessage>>,
    ) -> Self {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 8192];
        loop {
            while let Some(pos) = buffer.iter().position(|byte| *byte == 0) {
                let raw = buffer.drain(..=pos).collect::<Vec<u8>>();
                let frame = &raw[..raw.len() - 1];
                let Ok(text) = std::str::from_utf8(frame) else {
                    let reply = error_message(None, None, CODE_PARSE_ERROR, "Invalid UTF-8");
                    if write_pipe_message(&mut stream, &reply).await.is_err() {
                        return self;
                    }
                    continue;
                };
                if let Some(action) = self.maybe_hook(text, &mut hook) {
                    match action {
                        CdpPipeAction::Forward => {}
                        CdpPipeAction::Respond {
                            messages,
                            close_transport,
                        } => {
                            for message in &messages {
                                if write_pipe_message(&mut stream, message).await.is_err() {
                                    return self;
                                }
                            }
                            if close_transport {
                                let _ = stream.shutdown().await;
                                return self;
                            }
                            continue;
                        }
                        CdpPipeAction::Disconnect => {
                            let _ = stream.shutdown().await;
                            return self;
                        }
                        CdpPipeAction::Withhold => {
                            continue;
                        }
                    }
                }
                let exchange = self.handle_raw(text);
                for message in &exchange.messages {
                    if write_pipe_message(&mut stream, message).await.is_err() {
                        return self;
                    }
                }
                if exchange.close_transport {
                    let _ = stream.shutdown().await;
                    return self;
                }
            }

            if let Some(rx) = control.as_mut() {
                tokio::select! {
                    read = stream.read(&mut chunk) => {
                        match read {
                            Ok(0) | Err(_) => return self,
                            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                        }
                    }
                    msg = rx.recv() => {
                        match msg {
                            Some(PipeControlMessage::Push(value)) => {
                                if write_pipe_message(&mut stream, &value).await.is_err() {
                                    return self;
                                }
                            }
                            Some(PipeControlMessage::PushRawBytes(bytes)) => {
                                if stream.write_all(&bytes).await.is_err() {
                                    return self;
                                }
                            }
                            Some(PipeControlMessage::Disconnect) => {
                                let _ = stream.shutdown().await;
                                return self;
                            }
                            None => {
                                control = None;
                            }
                        }
                    }
                }
            } else {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return self,
                    Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                }
            }
        }
    }

    /// Creates a [`CdpPipeControl`] handle paired with its receiver for
    /// [`Self::serve_pipe_with`].
    #[must_use]
    pub fn pipe_control() -> (CdpPipeControl, mpsc::Receiver<PipeControlMessage>) {
        let (tx, rx) = mpsc::channel(64);
        (CdpPipeControl { tx }, rx)
    }

    pub(super) fn maybe_hook(
        &mut self,
        text: &str,
        hook: &mut Option<CdpPipeHook>,
    ) -> Option<CdpPipeAction> {
        let hook = hook.as_mut()?;
        let parsed: Value = serde_json::from_str(text).ok()?;
        let method = parsed.get("method")?.as_str()?.to_owned();
        let command = RecordedCdpCommand {
            id: parsed.get("id").and_then(Value::as_u64),
            method,
            session_id: parsed
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            params: parsed
                .get("params")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new())),
        };
        let action = hook(&command, self);
        if !matches!(action, CdpPipeAction::Forward) {
            self.received.push(command);
        }
        Some(action)
    }

    /// Processes one raw JSON-RPC message text and returns the outgoing CDP
    /// messages (events and response) in wire order.
    pub fn handle_raw(&mut self, raw: &str) -> CdpExchange {
        let parsed: Value = match serde_json::from_str(raw) {
            Ok(value) => value,
            Err(_) => {
                return CdpExchange {
                    messages: vec![error_message(
                        None,
                        None,
                        CODE_PARSE_ERROR,
                        "Message must be in JSON format",
                    )],
                    close_transport: false,
                };
            }
        };
        let Some(object) = parsed.as_object() else {
            return CdpExchange {
                messages: vec![error_message(
                    None,
                    None,
                    CODE_PARSE_ERROR,
                    "Message must be a JSON object",
                )],
                close_transport: false,
            };
        };
        let id = object.get("id").and_then(Value::as_u64);
        let session_id = object
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return CdpExchange {
                messages: vec![error_message(
                    id,
                    session_id.as_deref(),
                    CODE_INVALID_PARAMS,
                    "Message must have string 'method' property",
                )],
                close_transport: false,
            };
        };
        let params = object
            .get("params")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        self.received.push(RecordedCdpCommand {
            id,
            method: method.to_owned(),
            session_id: session_id.clone(),
            params: params.clone(),
        });
        self.dispatch(id, session_id.as_deref(), method, &params)
    }

    fn dispatch(
        &mut self,
        id: Option<u64>,
        session_id: Option<&str>,
        method: &str,
        params: &Value,
    ) -> CdpExchange {
        if let Some(sid) = session_id {
            if !self.sessions.contains_key(sid) {
                return CdpExchange {
                    messages: vec![error_message(
                        id,
                        Some(sid),
                        CODE_SESSION_NOT_FOUND,
                        "Session with given id not found.",
                    )],
                    close_transport: false,
                };
            }
            return self.dispatch_session(id, sid, method, params);
        }
        self.dispatch_browser(id, method, params)
    }

    fn dispatch_browser(&mut self, id: Option<u64>, method: &str, params: &Value) -> CdpExchange {
        match method {
            "Browser.getVersion" => ok_exchange(
                id,
                None,
                json!({
                    "protocolVersion": "1.3",
                    "product": self.product,
                    "revision": "@certified-fake",
                    "userAgent": format!("Mozilla/5.0 {}", self.product),
                    "jsVersion": "0.0.0",
                }),
            ),
            "Browser.close" => CdpExchange {
                messages: vec![ok_message(id, None, json!({}))],
                close_transport: true,
            },
            "Target.getTargets" => {
                let infos: Vec<Value> = self.targets.values().map(FakeTarget::info).collect();
                ok_exchange(id, None, json!({ "targetInfos": infos }))
            }
            "Target.createBrowserContext" => {
                let context_id = format!("CONTEXT-{}", self.next_context);
                self.next_context += 1;
                self.browser_contexts.insert(context_id.clone());
                ok_exchange(id, None, json!({ "browserContextId": context_id }))
            }
            "Target.getBrowserContexts" => {
                let ids: Vec<&str> = self.browser_contexts.iter().map(String::as_str).collect();
                ok_exchange(
                    id,
                    None,
                    json!({
                        "browserContextIds": ids,
                        "defaultBrowserContextId": self.default_context_id,
                    }),
                )
            }
            "Target.getTargetInfo" => self.get_target_info(id, None, params),
            "Browser.setDownloadBehavior"
            | "Browser.setPermission"
            | "Fetch.enable"
            | "Fetch.disable" => ok_exchange(id, None, json!({})),
            "Target.disposeBrowserContext" => self.dispose_browser_context(id, params),
            "Target.createTarget" => self.create_target(id, params),
            "Target.closeTarget" => self.close_target(id, params),
            "Target.attachToTarget" => self.attach_to_target(id, params),
            "Target.detachFromTarget" => self.detach_from_target(id, params),
            "Target.setDiscoverTargets" => self.set_discover_targets(id, params),
            "Target.setAutoAttach" => self.set_auto_attach(id, None, params),
            "Target.activateTarget" => self.activate_target(id, params),
            _ => err_exchange(
                id,
                None,
                CODE_METHOD_NOT_FOUND,
                &format!("'{method}' wasn't found"),
            ),
        }
    }

    fn dispatch_session(
        &mut self,
        id: Option<u64>,
        session_id: &str,
        method: &str,
        params: &Value,
    ) -> CdpExchange {
        let target_id = self
            .sessions
            .get(session_id)
            .map(|session| session.target_id.clone())
            .unwrap_or_default();
        match method {
            "Page.enable"
            | "Page.disable"
            | "Page.setBypassCSP"
            | "Page.setDownloadBehavior"
            | "Page.setInterceptFileChooserDialog"
            | "Page.removeScriptToEvaluateOnNewDocument"
            | "CSS.enable"
            | "CSS.disable"
            | "CSS.setStyleSheetText"
            | "Runtime.enable"
            | "Runtime.disable"
            | "Runtime.addBinding"
            | "Runtime.runIfWaitingForDebugger"
            | "Network.enable"
            | "Network.disable"
            | "Network.setBypassServiceWorker"
            | "Network.setExtraHTTPHeaders"
            | "Network.setCacheDisabled"
            | "Fetch.enable"
            | "Fetch.disable"
            | "DOM.enable"
            | "DOM.disable"
            | "Security.enable"
            | "Security.disable"
            | "Log.enable"
            | "Log.disable"
            | "Emulation.setFocusEmulationEnabled"
            | "Emulation.setDeviceMetricsOverride"
            | "Emulation.setTimezoneOverride"
            | "Emulation.setLocaleOverride"
            | "Emulation.setUserAgentOverride"
            | "Emulation.setTouchEmulationEnabled"
            | "Emulation.setGeolocationOverride"
            | "Emulation.setEmulatedMedia"
            | "Runtime.releaseObject"
            | "Runtime.releaseObjectGroup"
            | "Page.setLifecycleEventsEnabled"
            | "Page.bringToFront" => ok_exchange(id, Some(session_id), json!({})),
            "CSS.createStyleSheet" => {
                let sheet_id = self.next_world;
                self.next_world += 1;
                ok_exchange(
                    id,
                    Some(session_id),
                    json!({ "styleSheetId": format!("sheet-{sheet_id}") }),
                )
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                let script_id = self.next_world;
                self.next_world += 1;
                ok_exchange(
                    id,
                    Some(session_id),
                    json!({ "identifier": script_id.to_string() }),
                )
            }
            "Target.getTargetInfo" => self.get_target_info(id, Some(session_id), params),
            "Target.setAutoAttach" => self.set_auto_attach(id, Some(session_id), params),
            "Page.getFrameTree" => self.page_get_frame_tree(id, session_id, &target_id),
            "Page.createIsolatedWorld" => {
                self.page_create_isolated_world(id, session_id, &target_id, params)
            }
            "Emulation.setCPUThrottlingRate" => {
                Self::set_cpu_throttling_rate(id, session_id, params)
            }
            "Browser.getVersion" => ok_exchange(id, Some(session_id), self.version_payload()),
            _ => err_exchange(
                id,
                Some(session_id),
                CODE_METHOD_NOT_FOUND,
                &format!("'{method}' wasn't found"),
            ),
        }
    }

    fn version_payload(&self) -> Value {
        json!({
            "protocolVersion": "1.3",
            "product": self.product,
            "revision": "@certified-fake",
            "userAgent": format!("Mozilla/5.0 {}", self.product),
            "jsVersion": "0.0.0",
        })
    }

    fn page_get_frame_tree(
        &self,
        id: Option<u64>,
        session_id: &str,
        target_id: &str,
    ) -> CdpExchange {
        let Some(target) = self.targets.get(target_id) else {
            return err_exchange(
                id,
                Some(session_id),
                CODE_INVALID_PARAMS,
                "No target with given id found",
            );
        };
        ok_exchange(
            id,
            Some(session_id),
            json!({
                "frameTree": {
                    "frame": {
                        "id": target.frame_id,
                        "loaderId": target.loader_id,
                        "url": target.url,
                        "domainAndRegistry": "",
                        "securityOrigin": "://",
                        "mimeType": "text/html",
                    },
                    "childFrames": [],
                }
            }),
        )
    }

    fn page_create_isolated_world(
        &mut self,
        id: Option<u64>,
        session_id: &str,
        target_id: &str,
        params: &Value,
    ) -> CdpExchange {
        let Some(frame_id) = required_str(params, "frameId") else {
            return invalid_params(id, Some(session_id), "frameId");
        };
        let valid_frame = self
            .targets
            .get(target_id)
            .is_some_and(|target| target.frame_id == frame_id);
        if !valid_frame {
            return err_exchange(
                id,
                Some(session_id),
                CODE_SERVER_ERROR,
                "No frame for given id found",
            );
        }
        let context_id = self.next_world;
        self.next_world += 1;
        ok_exchange(
            id,
            Some(session_id),
            json!({ "executionContextId": context_id }),
        )
    }

    fn set_cpu_throttling_rate(id: Option<u64>, session_id: &str, params: &Value) -> CdpExchange {
        let Some(rate) = params.get("rate").and_then(Value::as_f64) else {
            return invalid_params(id, Some(session_id), "rate");
        };
        if rate < 1.0 {
            return err_exchange(
                id,
                Some(session_id),
                CODE_INVALID_PARAMS,
                "Throttling rate cannot be less than 1",
            );
        }
        ok_exchange(id, Some(session_id), json!({}))
    }

    fn get_target_info(
        &self,
        id: Option<u64>,
        session_id: Option<&str>,
        params: &Value,
    ) -> CdpExchange {
        let target_id = params
            .get("targetId")
            .and_then(Value::as_str)
            .or_else(|| {
                session_id
                    .and_then(|sid| self.sessions.get(sid))
                    .map(|session| session.target_id.as_str())
            })
            .or_else(|| self.targets.keys().next().map(String::as_str));
        let Some(target) = target_id.and_then(|tid| self.targets.get(tid)) else {
            return err_exchange(
                id,
                session_id,
                CODE_SERVER_ERROR,
                "No target with given id found",
            );
        };
        ok_exchange(id, session_id, json!({ "targetInfo": target.info() }))
    }

    fn dispose_browser_context(&mut self, id: Option<u64>, params: &Value) -> CdpExchange {
        let Some(context_id) = required_str(params, "browserContextId") else {
            return invalid_params(id, None, "browserContextId");
        };
        if !self.browser_contexts.remove(context_id) {
            return err_exchange(
                id,
                None,
                CODE_SERVER_ERROR,
                &format!("Failed to find context with id {context_id}"),
            );
        }
        let target_ids: Vec<String> = self
            .targets
            .values()
            .filter(|target| target.browser_context_id == context_id)
            .map(|target| target.target_id.clone())
            .collect();
        let mut messages = Vec::new();
        for target_id in target_ids {
            self.remove_target(&target_id, &mut messages);
        }
        messages.push(ok_message(id, None, json!({})));
        CdpExchange {
            messages,
            close_transport: false,
        }
    }

    fn create_target(&mut self, id: Option<u64>, params: &Value) -> CdpExchange {
        let Some(url) = required_str(params, "url") else {
            return invalid_params(id, None, "url");
        };
        let context_id = match params.get("browserContextId") {
            None | Some(Value::Null) => self.default_context_id.clone(),
            Some(Value::String(context_id)) => {
                if !self.browser_contexts.contains(context_id) {
                    return err_exchange(
                        id,
                        None,
                        CODE_SERVER_ERROR,
                        &format!("Failed to find browser context with id {context_id}"),
                    );
                }
                context_id.clone()
            }
            Some(_) => return invalid_params(id, None, "browserContextId"),
        };
        let target_num = self.next_target;
        self.next_target += 1;
        let target_id = format!("TARGET-{target_num}");
        let target = FakeTarget {
            target_id: target_id.clone(),
            target_type: "page".to_owned(),
            title: String::new(),
            url: url.to_owned(),
            attached_sessions: BTreeSet::new(),
            browser_context_id: context_id,
            frame_id: target_id.clone(),
            loader_id: format!("LOADER-{target_num}"),
        };
        let info = target.info();
        self.targets.insert(target_id.clone(), target);
        let mut messages = Vec::new();
        if self.discover_targets {
            messages.push(event_message(
                None,
                "Target.targetCreated",
                json!({ "targetInfo": info }),
            ));
        }
        messages.push(ok_message(id, None, json!({ "targetId": target_id })));
        CdpExchange {
            messages,
            close_transport: false,
        }
    }

    fn close_target(&mut self, id: Option<u64>, params: &Value) -> CdpExchange {
        let Some(target_id) = required_str(params, "targetId") else {
            return invalid_params(id, None, "targetId");
        };
        let mut messages = Vec::new();
        let existed = self.remove_target(target_id, &mut messages);
        if !existed {
            return err_exchange(id, None, CODE_SERVER_ERROR, "No target with given id found");
        }
        messages.push(ok_message(id, None, json!({ "success": true })));
        CdpExchange {
            messages,
            close_transport: false,
        }
    }

    fn remove_target(&mut self, target_id: &str, messages: &mut Vec<Value>) -> bool {
        let Some(target) = self.targets.remove(target_id) else {
            return false;
        };
        for session_id in target.attached_sessions {
            self.sessions.remove(&session_id);
            messages.push(event_message(
                None,
                "Target.detachedFromTarget",
                json!({
                    "sessionId": session_id,
                    "targetId": target_id,
                }),
            ));
        }
        if self.discover_targets {
            messages.push(event_message(
                None,
                "Target.targetDestroyed",
                json!({ "targetId": target_id }),
            ));
        }
        true
    }

    fn attach_to_target(&mut self, id: Option<u64>, params: &Value) -> CdpExchange {
        let Some(target_id) = required_str(params, "targetId") else {
            return invalid_params(id, None, "targetId");
        };
        let Some(target) = self.targets.get_mut(target_id) else {
            return err_exchange(
                id,
                None,
                CODE_INVALID_PARAMS,
                "No target with given id found",
            );
        };
        let session_id = format!("SESSION-{}", self.next_session);
        self.next_session += 1;
        target.attached_sessions.insert(session_id.clone());
        let info = target.info();
        self.sessions.insert(
            session_id.clone(),
            FakeSession {
                target_id: target_id.to_owned(),
            },
        );
        let mut messages = vec![event_message(
            None,
            "Target.attachedToTarget",
            json!({
                "sessionId": session_id,
                "targetInfo": info,
                "waitingForDebugger": false,
            }),
        )];
        messages.push(ok_message(id, None, json!({ "sessionId": session_id })));
        CdpExchange {
            messages,
            close_transport: false,
        }
    }

    fn detach_from_target(&mut self, id: Option<u64>, params: &Value) -> CdpExchange {
        let session_id = match params.get("sessionId") {
            Some(Value::String(sid)) => sid.clone(),
            Some(_) => return invalid_params(id, None, "sessionId"),
            None => {
                return err_exchange(id, None, CODE_SERVER_ERROR, "No session with given id");
            }
        };
        let Some(session) = self.sessions.remove(&session_id) else {
            return err_exchange(id, None, CODE_SERVER_ERROR, "No session with given id");
        };
        if let Some(target) = self.targets.get_mut(&session.target_id) {
            target.attached_sessions.remove(&session_id);
        }
        let messages = vec![
            event_message(
                None,
                "Target.detachedFromTarget",
                json!({
                    "sessionId": session_id,
                    "targetId": session.target_id,
                }),
            ),
            ok_message(id, None, json!({})),
        ];
        CdpExchange {
            messages,
            close_transport: false,
        }
    }

    fn set_discover_targets(&mut self, id: Option<u64>, params: &Value) -> CdpExchange {
        let Some(discover) = params.get("discover").and_then(Value::as_bool) else {
            return invalid_params(id, None, "discover");
        };
        let turning_on = discover && !self.discover_targets;
        self.discover_targets = discover;
        let mut messages = Vec::new();
        if turning_on {
            for target in self.targets.values() {
                messages.push(event_message(
                    None,
                    "Target.targetCreated",
                    json!({ "targetInfo": target.info() }),
                ));
            }
        }
        messages.push(ok_message(id, None, json!({})));
        CdpExchange {
            messages,
            close_transport: false,
        }
    }

    fn set_auto_attach(
        &mut self,
        id: Option<u64>,
        session_id: Option<&str>,
        params: &Value,
    ) -> CdpExchange {
        let Some(auto_attach) = params.get("autoAttach").and_then(Value::as_bool) else {
            return invalid_params(id, session_id, "autoAttach");
        };
        if params
            .get("waitForDebuggerOnStart")
            .and_then(Value::as_bool)
            .is_none()
        {
            return invalid_params(id, session_id, "waitForDebuggerOnStart");
        }
        self.auto_attach = auto_attach;
        ok_exchange(id, session_id, json!({}))
    }

    fn activate_target(&self, id: Option<u64>, params: &Value) -> CdpExchange {
        let Some(target_id) = required_str(params, "targetId") else {
            return invalid_params(id, None, "targetId");
        };
        if !self.targets.contains_key(target_id) {
            return err_exchange(
                id,
                None,
                CODE_INVALID_PARAMS,
                "No target with given id found",
            );
        }
        ok_exchange(id, None, json!({}))
    }
}

/// Control message for pushing unsolicited frames or closing a pipe-backed
/// [`CertifiedFakeCdp`].
#[derive(Clone, Debug)]
pub enum PipeControlMessage {
    /// Push a JSON event/message terminated by a NUL byte.
    Push(Value),
    /// Push raw NUL-delimited bytes directly onto the pipe.
    PushRawBytes(Vec<u8>),
    /// Close the server end of the pipe immediately.
    Disconnect,
}

/// Handle to push unsolicited events or trigger transport disconnects on a
/// pipe-backed [`CertifiedFakeCdp`].
#[derive(Clone, Debug)]
pub struct CdpPipeControl {
    tx: mpsc::Sender<PipeControlMessage>,
}

impl CdpPipeControl {
    /// Pushes one JSON message onto the pipe.
    pub async fn push(&self, message: Value) -> bool {
        self.tx
            .send(PipeControlMessage::Push(message))
            .await
            .is_ok()
    }

    /// Pushes raw bytes (which should end with `\0`) onto the pipe.
    pub async fn push_raw_bytes(&self, bytes: Vec<u8>) -> bool {
        self.tx
            .send(PipeControlMessage::PushRawBytes(bytes))
            .await
            .is_ok()
    }

    /// Closes the pipe transport cleanly from the browser side.
    pub async fn disconnect(&self) -> bool {
        self.tx.send(PipeControlMessage::Disconnect).await.is_ok()
    }
}

async fn write_pipe_message(stream: &mut DuplexStream, message: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(message).expect("invariant: JSON Value serializes");
    bytes.push(0);
    stream.write_all(&bytes).await
}

fn required_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn ok_message(id: Option<u64>, session_id: Option<&str>, result: Value) -> Value {
    let mut object = Map::new();
    if let Some(id) = id {
        object.insert("id".to_owned(), json!(id));
    }
    if let Some(session_id) = session_id {
        object.insert("sessionId".to_owned(), json!(session_id));
    }
    object.insert("result".to_owned(), result);
    Value::Object(object)
}

fn error_message(id: Option<u64>, session_id: Option<&str>, code: i64, message: &str) -> Value {
    let mut object = Map::new();
    if let Some(id) = id {
        object.insert("id".to_owned(), json!(id));
    }
    if let Some(session_id) = session_id {
        object.insert("sessionId".to_owned(), json!(session_id));
    }
    object.insert(
        "error".to_owned(),
        json!({
            "code": code,
            "message": message,
        }),
    );
    Value::Object(object)
}

fn event_message(session_id: Option<&str>, method: &str, params: Value) -> Value {
    let mut object = Map::new();
    object.insert("method".to_owned(), json!(method));
    object.insert("params".to_owned(), params);
    if let Some(session_id) = session_id {
        object.insert("sessionId".to_owned(), json!(session_id));
    }
    Value::Object(object)
}

fn ok_exchange(id: Option<u64>, session_id: Option<&str>, result: Value) -> CdpExchange {
    CdpExchange {
        messages: vec![ok_message(id, session_id, result)],
        close_transport: false,
    }
}

fn err_exchange(
    id: Option<u64>,
    session_id: Option<&str>,
    code: i64,
    message: &str,
) -> CdpExchange {
    CdpExchange {
        messages: vec![error_message(id, session_id, code, message)],
        close_transport: false,
    }
}

fn invalid_params(id: Option<u64>, session_id: Option<&str>, field: &str) -> CdpExchange {
    err_exchange(
        id,
        session_id,
        CODE_INVALID_PARAMS,
        &format!("Invalid parameters: Failed to deserialize params.{field}"),
    )
}

#[cfg(test)]
mod tests;
