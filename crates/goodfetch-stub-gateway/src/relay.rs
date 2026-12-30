//! A Client's Connection through the gateway (ADR 0096), answered as
//! Goodfetch Cloud's gateway answers it. The gateway accepts Clients per
//! Product as an engine does, under the Daemon's version rule (ADR 0066),
//! and signs a Client in by the token its `hello` presents (spec #586's
//! duty 8). It answers the Client's `hello`
//! with the Product it needs and its own engine instance, `run.list` from
//! its own index, and a start (`run.start` or a crawl's) by starting the
//! run on a new Attached engine of the Product the routing rule picks
//! (`product_for_run`): Foxhound for a Recipe that names Foxhound, else the
//! Client's. A start that names a Run ID its index holds, or
//! one another start is starting, goes to that run's engine. Every other
//! message goes, byte for byte, to the engine that owns the run its params
//! name, or to an engine of the Client's Product when it names none, each
//! over a Connection of the Client's own to that engine's private endpoint;
//! whatever an engine sends back reaches the Client as it is, so a call the
//! run's engine lacks is refused by that engine (ADRs 0095 and 0096). Only
//! a gateway given no Foxhound executable refuses a Foxhound Client at
//! `hello`, or a start that needs Foxhound, itself with `not_in_product`.
//!
//! Size: one concern, the gateway's Client relay (`Gateway`) together with its
//! Cloud cookie-replay policy enforcement and kill-switch teardown, kept in one
//! owner so policy locks, run-index routing, and engine teardowns stay cohesive.

mod wire;

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::endpoint::same_token;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::rpc::version_refusal;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_protocol::audit::RefusalReason;
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::checkpoint::RUN_RESUME;
use goodfetch_protocol::connection::{
    CANCEL, EngineInstance, HELLO, HelloParams, HelloResult, PROTOCOL_VERSION_UNSUPPORTED,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::RUN_NEW_PAGE;
use goodfetch_protocol::page::identity::{IDENTITY_DELETE, IDENTITY_IMPORT, IDENTITY_LIST};
use goodfetch_protocol::page::session::{
    RUN_NEW_SESSION, SESSION_CLOSE, SESSION_NEW_PAGE, SESSION_SAVE_IDENTITY,
};
use goodfetch_protocol::page::storage::{SESSION_ADD_COOKIES, SESSION_COOKIES};
use goodfetch_protocol::routing::{RunStart, Starter, Target, product_for_run};
use goodfetch_protocol::run::{RUN_LIST, RUN_STOP};
use goodfetch_protocol::settings::SETTING_LOCKED;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OnceCell, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use self::wire::{
    extract_cookie_domains, extract_saved_identity_domains, failure, named_run, no_foxhound,
    no_foxhound_for_start, policy_refusal_value, refusal, replied, revoke_engine_call,
    teardown_call,
};

use crate::cookie_replay::{
    CookieReplayPolicy, PolicyRefusal, START_METHODS, StateFileDomains, TrackedRun,
    extract_domains_from_state_file_text, state_file_paths_from_params,
};
use crate::engines::{Engine, Engines, Line, Relayed, version};
use crate::index::RunIndex;
use crate::sync::AsyncMutex as Mutex;

/// The operations that start a run, each on an engine of the Product the
/// routing rule picks — Foxhound for a Recipe that names Foxhound, else the
/// Client's for a new run: `run.start`, `crawl.start`, `recipe.start`, and
/// `catalog_run.start`. The rule reads a start's target only for a starter the
/// gateway never has, a Schedule or Goodfetch Cloud (ADR 0096), so the
/// gateway names none.
const STARTS: [&str; 4] = START_METHODS;
/// The gateway's WebSocket listener, as its log records name it: no
/// listener of an engine's endpoint table (ADR 0067), which the Stub
/// gateway is not in.
const LISTENER: &str = "stub_gateway";
/// How many messages wait for a Client's socket before senders wait.
const OUTGOING: usize = 256;

/// Outcome of `POST /admin/revoked-domains`.
pub(crate) enum RevokeDomainOutcome {
    /// Domain added to the kill switch and every active Session/Run tore down
    /// cleanly (`200 OK`).
    Complete(Value),
    /// Domain added to the kill switch, but one or more active Sessions or Runs
    /// failed to tear down cleanly (non-200 response with `teardown_errors`).
    PartialTeardown(Value),
}

/// The gateway's engines and its own index.
pub(crate) struct Gateway {
    engines: Engines,
    index: Mutex<RunIndex>,
    /// The engine of each Product that answers what names no run: Collie's
    /// and Foxhound's, each started the first time.
    defaults: [OnceCell<Arc<Engine>>; 2],
    /// The token a program's `hello` presents.
    token: String,
    /// The gateway process, as its `hello` names it.
    instance: EngineInstance,
    /// Cloud Operator cookie-replay boundary and revoked-domain kill switch.
    policy: Mutex<CookieReplayPolicy>,
    /// Optional JSONL Cloud Audit log file path.
    audit_log: Option<PathBuf>,
    /// Task owner for blocking filesystem work (audit appends, `state_file` inspection).
    owner: Arc<TaskOwner>,
}

impl Gateway {
    /// A gateway over `engines`, signing programs in with `token`, its
    /// instance drawn from `entropy`, enforcing `policy`.
    pub(crate) fn new(
        engines: Engines,
        token: String,
        entropy: &mut Entropy,
        policy: CookieReplayPolicy,
        audit_log: Option<PathBuf>,
        owner: Arc<TaskOwner>,
    ) -> Self {
        Self {
            engines,
            index: Mutex::default(),
            defaults: Default::default(),
            token,
            instance: EngineInstance::new(format!("stub-gateway-{:016x}", entropy.next_u64())),
            policy: Mutex::new(policy),
            audit_log,
            owner,
        }
    }

    /// The gateway's configured sign-in token.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Adds `domain` to Goodfetch Cloud's revoked-domain kill switch,
    /// immediately terminates active Cloud virtual-browser authenticated
    /// Sessions and Runs targeting it, and records the revocation in the Cloud
    /// Audit log (ADRs 0056 and 0150; ticket #4599).
    ///
    /// Inspects every `session.close` and `run.stop` result; any missing engine
    /// owner, transport error, or JSON-RPC error is reported in
    /// `teardown_errors` and yields [`RevokeDomainOutcome::PartialTeardown`].
    ///
    /// # Errors
    ///
    /// When `domain` is empty or invalid.
    pub(crate) async fn revoke_domain(
        &self,
        domain: &str,
        reason: &str,
    ) -> Result<RevokeDomainOutcome, String> {
        let impact = self.policy.lock().await.revoke_domain(domain, reason)?;
        let mut closed_sessions = Vec::new();
        let mut stopped_runs = Vec::new();
        let mut teardown_errors = Vec::new();

        for (session_id, run_id) in &impact.sessions {
            let engine = self.index.lock().await.owner(run_id);
            match revoke_engine_call(
                engine.as_deref(),
                SESSION_CLOSE.name,
                json!({ "session_id": session_id }),
            )
            .await
            {
                Ok(()) => closed_sessions.push(session_id.clone()),
                Err(error) => {
                    tracing::error!(
                        session_id,
                        run_id,
                        %error,
                        "failed to close revoked Session"
                    );
                    teardown_errors.push(json!({
                        "kind": "session",
                        "session_id": session_id,
                        "run_id": run_id,
                        "error": error,
                    }));
                }
            }
        }
        for run_id in &impact.runs {
            let engine = self.index.lock().await.owner(run_id);
            match revoke_engine_call(
                engine.as_deref(),
                RUN_STOP.name,
                json!({ "run_id": run_id }),
            )
            .await
            {
                Ok(()) => stopped_runs.push(run_id.clone()),
                Err(error) => {
                    tracing::error!(run_id, %error, "failed to stop revoked Run");
                    teardown_errors.push(json!({
                        "kind": "run",
                        "run_id": run_id,
                        "error": error,
                    }));
                }
            }
        }
        let audit_entry = json!({
            "event": "cloud_domain_revoked",
            "domain": impact.domain,
            "reason": impact.reason,
            "terminated_sessions": closed_sessions,
            "terminated_runs": stopped_runs,
            "teardown_errors": teardown_errors,
        });
        self.record_audit(&audit_entry).await;
        let body = json!({
            "domain": impact.domain,
            "revoked": true,
            "terminated_sessions": closed_sessions,
            "terminated_runs": stopped_runs,
            "teardown_errors": teardown_errors,
        });
        if teardown_errors.is_empty() {
            Ok(RevokeDomainOutcome::Complete(body))
        } else {
            Ok(RevokeDomainOutcome::PartialTeardown(body))
        }
    }

    /// Kills its engines, and returns once each has exited and been reaped.
    pub(crate) async fn stop(&self) {
        self.engines.stop().await;
    }

    /// Serves one Client's WebSocket until it
    /// closes, its tasks `owner`'s.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the Client's Connections to its engines.
    pub(crate) async fn serve<S>(self: Arc<Self>, socket: WebSocketStream<S>, owner: TaskOwner)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sink, mut stream) = socket.split();
        let (outgoing, mut sending) = mpsc::channel::<String>(OUTGOING);
        let sink_cancel = owner.child_token();
        owner.spawn(async move {
            loop {
                let next = tokio::select! {
                    biased;
                    () = sink_cancel.cancelled() => return,
                    next = sending.recv() => next,
                };
                let Some(text) = next else { break };
                if sink.send(Message::text(text)).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        });
        let Some(client) = (tokio::select! {
            biased;
            () = owner.cancelled() => None,
            client = self.opened(&mut stream, &outgoing) => client,
        }) else {
            drop(outgoing);
            owner.wait().await;
            owner.stop().await;
            return;
        };
        let links: Links = Arc::new(Mutex::new(BTreeMap::new()));
        loop {
            let next = tokio::select! {
                biased;
                () = owner.cancelled() => break,
                msg = stream.next() => msg,
            };
            let Some(Ok(message)) = next else { break };
            let text = match message {
                Message::Text(text) => text.to_string(),
                Message::Close(_) => break,
                _ => continue,
            };
            self.dispatch_message(text, &client, &links, &outgoing, &owner)
                .await;
        }
        owner.cancel();
        links.lock().await.clear();
        drop(links);
        drop(outgoing);
        owner.stop().await;
    }

    /// Routes one JSON-RPC text frame from `client` through the gateway.
    async fn dispatch_message(
        self: &Arc<Self>,
        text: String,
        client: &Client,
        links: &Links,
        outgoing: &mpsc::Sender<String>,
        owner: &TaskOwner,
    ) {
        let Ok(request) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let id = request.get("id").cloned();
        let owned_peer = || OwnedPeer {
            client: client.clone(),
            links: Arc::clone(links),
            outgoing: outgoing.clone(),
        };
        match (request["method"].as_str(), id) {
            (Some(method), Some(id)) if method == RUN_LIST.name => {
                self.spawn_run_list(request["params"].clone(), id, owned_peer(), owner);
            }
            (Some(method), Some(id)) if STARTS.contains(&method) => {
                self.spawn_start(
                    method.to_owned(),
                    request["params"].clone(),
                    id,
                    owned_peer(),
                    owner,
                );
            }
            (Some(CANCEL), _) => {
                let active_links: Vec<Arc<Line>> = links
                    .lock()
                    .await
                    .values()
                    .filter_map(|cell| cell.get().cloned())
                    .collect();
                for link in active_links {
                    let _ = link.send(&text).await;
                }
            }
            (Some(method), Some(id)) if is_cookie_replay_guarded(method) => {
                self.spawn_guarded_call(
                    method.to_owned(),
                    request["params"].clone(),
                    id,
                    owned_peer(),
                    owner,
                );
            }
            (_, id) => {
                let forwarded = self
                    .forward(&request, &text, client, links, outgoing, owner.token())
                    .await;
                if let (Err(error), Some(id)) = (forwarded, id) {
                    let _ = outgoing
                        .send(failure(
                            &id,
                            ProtocolFailure::InternalError,
                            &error.to_string(),
                        ))
                        .await;
                }
            }
        }
    }

    fn spawn_run_list(
        self: &Arc<Self>,
        params: Value,
        id: Value,
        peer: OwnedPeer,
        owner: &TaskOwner,
    ) {
        let gateway = Arc::clone(self);
        let cancel = owner.child_token();
        owner.spawn(async move {
            let answer = gateway.run_list(params, &peer.as_ref(), &cancel).await;
            let _ = peer.outgoing.send(replied(answer, &id)).await;
        });
    }

    fn spawn_start(
        self: &Arc<Self>,
        method: String,
        params: Value,
        id: Value,
        peer: OwnedPeer,
        owner: &TaskOwner,
    ) {
        let gateway = Arc::clone(self);
        let cancel = owner.child_token();
        owner.spawn(async move {
            let answer = gateway
                .start(&method, params, &id, &peer.as_ref(), &cancel)
                .await;
            let _ = peer.outgoing.send(replied(answer, &id)).await;
        });
    }

    fn spawn_guarded_call(
        self: &Arc<Self>,
        method: String,
        params: Value,
        id: Value,
        peer: OwnedPeer,
        owner: &TaskOwner,
    ) {
        let gateway = Arc::clone(self);
        let cancel = owner.child_token();
        owner.spawn(async move {
            if let Err(error) = gateway
                .guarded_call(&method, &params, &id, &peer.as_ref(), &cancel)
                .await
            {
                let _ = peer
                    .outgoing
                    .send(failure(
                        &id,
                        ProtocolFailure::InternalError,
                        &error.to_string(),
                    ))
                    .await;
            }
        });
    }

    /// The Client's `hello`, answered; `None` when the Connection did not
    /// open with one, or the gateway refused it.
    async fn opened<S>(
        &self,
        stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>,
        outgoing: &mpsc::Sender<String>,
    ) -> Option<Client>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let text = loop {
            match stream.next().await? {
                Ok(Message::Text(text)) => break text.to_string(),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        };
        let request: Value = serde_json::from_str(&text).ok()?;
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let hello = (request["method"] == HELLO)
            .then(|| serde_json::from_value::<HelloParams>(request["params"].clone()).ok())
            .flatten();
        let Some((hello, needs)) = hello.and_then(|hello| hello.needs.map(|needs| (hello, needs)))
        else {
            let _ = outgoing
                .send(failure(
                    &id,
                    ProtocolFailure::InvalidRequest,
                    "a Connection opens with a `hello` that names the Product it needs",
                ))
                .await;
            return None;
        };
        // A Client signs in with the token its `hello` presents; one that
        // presents none or another is closed unanswered, as an engine
        // closes it (ADR 0024).
        let reason = match hello.token.as_deref() {
            None => Some(RefusalReason::TokenMissing),
            Some(token) if !same_token(token, &self.token) => Some(RefusalReason::TokenWrong),
            Some(_) => None,
        };
        if let Some(reason) = reason {
            tracing::warn!(
                listener = LISTENER,
                reason = reason.as_str(),
                "the gateway refused a Connection"
            );
            return None;
        }
        if let Some((message, details)) = version_refusal(hello.protocol_version, false) {
            let _ = outgoing
                .send(refusal(
                    &id,
                    &PROTOCOL_VERSION_UNSUPPORTED,
                    message,
                    &details,
                ))
                .await;
            return None;
        }
        if !self.engines.runs(needs) {
            let _ = outgoing.send(no_foxhound(&id)).await;
            return None;
        }
        let result = HelloResult {
            protocol_version: PROTOCOL_VERSION.min(hello.protocol_version),
            product: needs,
            product_version: version(),
            engine_instance: self.instance.clone(),
            private_endpoint: None,
            // Each call goes on to an engine over a Connection of the
            // Client's own, which that engine caps.
            max_calls_in_flight: goodfetch_engine::rpc::max_calls_in_flight(),
            // The stub resolves no settings of its own.
            timeouts: Vec::new(),
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        outgoing.send(reply.to_string()).await.ok()?;
        Some(Client {
            needs,
            relayed: Arc::new(Relayed {
                surface: hello.surface,
                form: hello.form,
                log_level: hello.log_level,
                settings: hello.settings,
                handlers: hello.handlers,
            }),
        })
    }

    /// Sends `text` to the engine `request` belongs to, over the Client's
    /// own Connection to it, opened the first time.
    async fn forward(
        &self,
        request: &Value,
        text: &str,
        client: &Client,
        links: &Links,
        outgoing: &mpsc::Sender<String>,
        cancel: &CancellationToken,
    ) -> io::Result<()> {
        let engine = self.engine_for_params(&request["params"], client).await?;
        let link = link_for(&engine, client, links, outgoing, cancel).await?;
        link.send(text).await
    }

    /// Resolves the owning engine for `params` (by `run_id`, `run`, tracked
    /// `session_id`, or tracked `page_id` / `locator.page_id`), falling back to
    /// the default engine for `client.needs`.
    async fn engine_for_params(&self, params: &Value, client: &Client) -> io::Result<Arc<Engine>> {
        let named = if let Some(run_id) = named_run(params) {
            Some(run_id.to_owned())
        } else {
            let policy = self.policy.lock().await;
            params["session_id"]
                .as_str()
                .and_then(|session_id| policy.run_of_session(session_id))
                .or_else(|| {
                    params["page_id"]
                        .as_str()
                        .or_else(|| params["locator"]["page_id"].as_str())
                        .and_then(|page_id| policy.run_of_page(page_id))
                })
                .map(ToOwned::to_owned)
        };
        let owning = match named.as_deref() {
            Some(run_id) => self.index.lock().await.owner(run_id),
            None => None,
        };
        match owning {
            Some(engine) => Ok(engine),
            None => self.default_engine(client.needs).await,
        }
    }

    /// Evaluates Goodfetch Cloud's cookie-replay policy before forwarding
    /// session/identity/resume operations, re-checks under lock after engine
    /// execution to close TOCTOU revocation windows (tearing down if revoked
    /// mid-flight), updates active tracking upon commit, and returns the exact
    /// engine reply or policy refusal to `outgoing`.
    async fn guarded_call(
        &self,
        method: &str,
        params: &Value,
        id: &Value,
        peer: &RelayPeer<'_>,
        cancel: &CancellationToken,
    ) -> io::Result<()> {
        if method == SESSION_SAVE_IDENTITY.name {
            return self.handle_save_identity(params, id, peer, cancel).await;
        }
        let Some(state_file_domains) =
            race_cancel_value(cancel, self.read_state_file_domains(method, params)).await
        else {
            return Ok(());
        };
        let (run_id_for_audit, outcome) = self
            .precheck_guarded_call(method, params, &state_file_domains)
            .await;
        let action = match outcome {
            Ok(action) => action,
            Err(policy_refusal) => {
                self.send_policy_refusal(
                    method,
                    run_id_for_audit.as_deref(),
                    id,
                    peer.outgoing,
                    &policy_refusal,
                )
                .await;
                return Ok(());
            }
        };

        let Some(engine) = race_cancel(cancel, self.engine_for_params(params, peer.client)).await?
        else {
            return Ok(());
        };
        let Some(link) = race_cancel(
            cancel,
            link_for(&engine, peer.client, peer.links, peer.outgoing, cancel),
        )
        .await?
        else {
            return Ok(());
        };
        let answered = race_cancel(
            cancel,
            link.call_with_id(id.clone(), method, params.clone()),
        )
        .await?;
        drop(link);
        let Some(answered) = answered else {
            return Ok(());
        };
        if answered.get("result").is_some()
            && let Err(policy_refusal) = self.commit_guarded_call(&engine, action, &answered).await
        {
            self.send_policy_refusal(
                method,
                run_id_for_audit.as_deref(),
                id,
                peer.outgoing,
                &policy_refusal,
            )
            .await;
            return Ok(());
        }
        let _ = peer.outgoing.send(replied(Ok(answered), id)).await;
        Ok(())
    }

    async fn precheck_guarded_call(
        &self,
        method: &str,
        params: &Value,
        state_file_domains: &StateFileDomains,
    ) -> (Option<String>, Result<GuardAction, PolicyRefusal>) {
        let policy = self.policy.lock().await;
        let run_id = named_run(params).map(ToOwned::to_owned).or_else(|| {
            params["session_id"]
                .as_str()
                .and_then(|session_id| policy.run_of_session(session_id))
                .map(ToOwned::to_owned)
        });
        let result = match method {
            m if m == RUN_NEW_SESSION.name => {
                let run_id = params["run_id"].as_str().unwrap_or_default();
                policy
                    .check_new_session(run_id, params, state_file_domains)
                    .map(|domains| GuardAction::OpenSession {
                        run_id: run_id.to_owned(),
                        domains,
                        is_default: false,
                    })
            }
            m if m == RUN_NEW_PAGE.name => {
                let run_id = params["run_id"].as_str().unwrap_or_default();
                policy
                    .check_new_page(run_id)
                    .map(|domains| GuardAction::OpenSession {
                        run_id: run_id.to_owned(),
                        domains,
                        is_default: true,
                    })
            }
            m if m == SESSION_NEW_PAGE.name => {
                let session_id = params["session_id"].as_str().unwrap_or_default();
                let owning_run = policy.run_of_session(session_id).map(ToOwned::to_owned);
                policy
                    .check_session_not_revoked(session_id, "session.source", "session_new_page")
                    .map(|()| GuardAction::SessionPage { run_id: owning_run })
            }
            m if m == RUN_RESUME.name => {
                let run_id = params["run_id"].as_str().unwrap_or_default();
                policy
                    .check_resume(run_id, params, state_file_domains)
                    .map(|tracked| GuardAction::Resume {
                        run_id: run_id.to_owned(),
                        tracked,
                    })
            }
            m if m == IDENTITY_IMPORT.name => policy
                .check_identity_import(params, state_file_domains)
                .map(|(name, domains)| GuardAction::IdentityImport { name, domains }),
            m if m == SESSION_ADD_COOKIES.name => {
                let session_id = params["session_id"].as_str().unwrap_or_default();
                policy.check_add_cookies(session_id, params).map(|domains| {
                    GuardAction::AddCookies {
                        session_id: session_id.to_owned(),
                        domains,
                    }
                })
            }
            m if m == SESSION_CLOSE.name => Ok(GuardAction::CloseSession {
                session_id: params["session_id"].as_str().unwrap_or_default().to_owned(),
            }),
            _ => Ok(GuardAction::None),
        };
        (run_id, result)
    }

    /// Hardened `session.save_identity` guard: resolves `run_id_for_audit` via
    /// `run_of_session`, inspects `session.cookies` pre-save to refuse
    /// unverified/revoked cookies before writing, then inspects `identity.list`
    /// post-save and rolls back via `identity.delete` if any stored domain
    /// (including `localStorage` origins) is unverified, empty, or revoked
    /// mid-flight.
    async fn handle_save_identity(
        &self,
        params: &Value,
        id: &Value,
        peer: &RelayPeer<'_>,
        cancel: &CancellationToken,
    ) -> io::Result<()> {
        let session_id = params["session_id"].as_str().unwrap_or_default();
        let requested_name = params["name"].as_str().unwrap_or_default();
        let (run_id_for_audit, precheck) = {
            let policy = self.policy.lock().await;
            let run_id = policy.run_of_session(session_id).map(ToOwned::to_owned);
            let result = policy.check_save_identity_precheck(session_id, None);
            (run_id, result)
        };
        if let Err(policy_refusal) = precheck {
            self.send_policy_refusal(
                SESSION_SAVE_IDENTITY.name,
                run_id_for_audit.as_deref(),
                id,
                peer.outgoing,
                &policy_refusal,
            )
            .await;
            return Ok(());
        }

        let Some(engine) = race_cancel(cancel, self.engine_for_params(params, peer.client)).await?
        else {
            return Ok(());
        };
        let Some(cookies_precheck) = race_cancel(
            cancel,
            self.precheck_save_identity_cookies(&engine, session_id),
        )
        .await?
        else {
            return Ok(());
        };
        if let Err(policy_refusal) = cookies_precheck {
            self.send_policy_refusal(
                SESSION_SAVE_IDENTITY.name,
                run_id_for_audit.as_deref(),
                id,
                peer.outgoing,
                &policy_refusal,
            )
            .await;
            return Ok(());
        }

        let Some(link) = race_cancel(
            cancel,
            link_for(&engine, peer.client, peer.links, peer.outgoing, cancel),
        )
        .await?
        else {
            return Ok(());
        };
        let answered = race_cancel(
            cancel,
            link.call_with_id(id.clone(), SESSION_SAVE_IDENTITY.name, params.clone()),
        )
        .await?;
        drop(link);
        let Some(answered) = answered else {
            return Ok(());
        };
        if answered.get("result").is_none() {
            let _ = peer.outgoing.send(replied(Ok(answered), id)).await;
            return Ok(());
        }

        let saved_name = answered["result"]["name"]
            .as_str()
            .unwrap_or(requested_name)
            .to_owned();
        if let Err(policy_refusal) = self
            .verify_saved_identity_post_save(&engine, session_id, &saved_name)
            .await?
        {
            self.send_policy_refusal(
                SESSION_SAVE_IDENTITY.name,
                run_id_for_audit.as_deref(),
                id,
                peer.outgoing,
                &policy_refusal,
            )
            .await;
            return Ok(());
        }
        let _ = peer.outgoing.send(replied(Ok(answered), id)).await;
        Ok(())
    }

    async fn precheck_save_identity_cookies(
        &self,
        engine: &Engine,
        session_id: &str,
    ) -> io::Result<Result<(), PolicyRefusal>> {
        let cookies_reply = engine
            .call(SESSION_COOKIES.name, json!({ "session_id": session_id }))
            .await?;
        if cookies_reply.get("result").is_none() {
            return Ok(Ok(()));
        }
        let cookie_domains = extract_cookie_domains(&cookies_reply);
        Ok(self
            .policy
            .lock()
            .await
            .check_save_identity_precheck(session_id, Some(&cookie_domains)))
    }

    async fn verify_saved_identity_post_save(
        &self,
        engine: &Engine,
        session_id: &str,
        saved_name: &str,
    ) -> io::Result<Result<(), PolicyRefusal>> {
        let list_reply = engine.call(IDENTITY_LIST.name, json!({})).await?;
        let saved_domains = extract_saved_identity_domains(&list_reply, saved_name);
        let commit = {
            let mut policy = self.policy.lock().await;
            match policy.check_saved_identity_commit(Some(session_id), &saved_domains) {
                Ok(verified) => {
                    policy.record_saved_identity(saved_name.to_owned(), verified);
                    Ok(())
                }
                Err(policy_refusal) => {
                    policy.remove_saved_identity(saved_name);
                    Err(policy_refusal)
                }
            }
        };
        if commit.is_err() {
            teardown_call(
                engine,
                IDENTITY_DELETE.name,
                json!({ "name": saved_name }),
                "Saved identity rollback",
            )
            .await;
        }
        Ok(commit)
    }

    async fn commit_guarded_call(
        &self,
        engine: &Engine,
        action: GuardAction,
        answered: &Value,
    ) -> Result<(), PolicyRefusal> {
        match action {
            GuardAction::OpenSession {
                run_id,
                domains,
                is_default,
            } => {
                self.commit_open_session(engine, run_id, domains, is_default, answered)
                    .await
            }
            GuardAction::SessionPage { run_id } => {
                if let (Some(page_id), Some(run_id)) =
                    (answered["result"]["page_id"].as_str(), run_id)
                {
                    self.policy
                        .lock()
                        .await
                        .record_page(page_id.to_owned(), run_id);
                }
                Ok(())
            }
            GuardAction::Resume { run_id, tracked } => {
                self.commit_resume(engine, run_id, tracked, answered).await
            }
            GuardAction::IdentityImport { name, domains } => {
                self.commit_identity_import(engine, name, domains, answered)
                    .await
            }
            GuardAction::AddCookies {
                session_id,
                domains,
            } => self.commit_add_cookies(engine, session_id, domains).await,
            GuardAction::CloseSession { session_id } => {
                self.policy.lock().await.mark_session_closed(&session_id);
                Ok(())
            }
            GuardAction::None => Ok(()),
        }
    }

    async fn commit_open_session(
        &self,
        engine: &Engine,
        run_id: String,
        domains: Vec<String>,
        is_default: bool,
        answered: &Value,
    ) -> Result<(), PolicyRefusal> {
        let Some(session_id) = answered["result"]["session_id"].as_str() else {
            return Ok(());
        };
        let source_kind = if is_default {
            "run_new_page"
        } else {
            "run_session_source"
        };
        let commit = {
            let mut policy = self.policy.lock().await;
            match policy.check_session_commit(&run_id, source_kind, &domains) {
                Ok(()) => {
                    if let Some(page_id) = answered["result"]["page_id"].as_str() {
                        policy.record_page(page_id.to_owned(), run_id.clone());
                    }
                    if is_default {
                        policy.record_default_session(session_id.to_owned(), run_id, domains);
                    } else {
                        policy.record_session(session_id.to_owned(), run_id, domains);
                    }
                    Ok(())
                }
                Err(policy_refusal) => {
                    policy.record_revoked_session(
                        session_id.to_owned(),
                        run_id,
                        domains,
                        policy_refusal.domain.clone(),
                    );
                    Err(policy_refusal)
                }
            }
        };
        if commit.is_err() {
            teardown_call(
                engine,
                SESSION_CLOSE.name,
                json!({ "session_id": session_id }),
                "TOCTOU Session teardown",
            )
            .await;
        }
        commit
    }

    async fn commit_resume(
        &self,
        engine: &Engine,
        run_id: String,
        tracked: TrackedRun,
        answered: &Value,
    ) -> Result<(), PolicyRefusal> {
        let resumed_id = answered["result"]["run_id"]
            .as_str()
            .map_or(run_id, ToOwned::to_owned);
        let commit = {
            let mut policy = self.policy.lock().await;
            match policy.check_run_commit(&resumed_id, "run_resume", &tracked) {
                Ok(()) => {
                    policy.record_resumed_run(resumed_id.clone(), tracked);
                    Ok(())
                }
                Err(policy_refusal) => {
                    policy.record_revoked_run(
                        resumed_id.clone(),
                        tracked,
                        policy_refusal.domain.clone(),
                    );
                    Err(policy_refusal)
                }
            }
        };
        if commit.is_err() {
            teardown_call(
                engine,
                RUN_STOP.name,
                json!({ "run_id": resumed_id }),
                "TOCTOU Run teardown",
            )
            .await;
        }
        commit
    }

    async fn commit_identity_import(
        &self,
        engine: &Engine,
        name: String,
        mut domains: Vec<String>,
        answered: &Value,
    ) -> Result<(), PolicyRefusal> {
        let saved_name = answered["result"]["name"]
            .as_str()
            .map_or(name, ToOwned::to_owned);
        if let Some(reported) = answered["result"]["domains"].as_array() {
            for item in reported {
                if let Some(domain) = item.as_str() {
                    domains.push(domain.to_owned());
                }
            }
        }
        let commit = {
            let mut policy = self.policy.lock().await;
            match policy.check_saved_identity_commit(None, &domains) {
                Ok(verified) => {
                    policy.record_saved_identity(saved_name.clone(), verified);
                    Ok(())
                }
                Err(policy_refusal) => {
                    policy.remove_saved_identity(&saved_name);
                    Err(policy_refusal)
                }
            }
        };
        if commit.is_err() {
            teardown_call(
                engine,
                IDENTITY_DELETE.name,
                json!({ "name": saved_name }),
                "Saved identity rollback",
            )
            .await;
        }
        commit
    }

    async fn commit_add_cookies(
        &self,
        engine: &Engine,
        session_id: String,
        domains: Vec<String>,
    ) -> Result<(), PolicyRefusal> {
        let commit = {
            let mut policy = self.policy.lock().await;
            match policy.check_add_cookies_commit(&session_id, &domains) {
                Ok(()) => {
                    policy.record_session_domains(&session_id, domains);
                    Ok(())
                }
                Err(policy_refusal) => {
                    policy.mark_session_revoked(&session_id, policy_refusal.domain.clone());
                    Err(policy_refusal)
                }
            }
        };
        if commit.is_err() {
            teardown_call(
                engine,
                SESSION_CLOSE.name,
                json!({ "session_id": session_id }),
                "TOCTOU Session teardown",
            )
            .await;
        }
        commit
    }

    async fn send_policy_refusal(
        &self,
        method: &str,
        run_id_for_audit: Option<&str>,
        id: &Value,
        outgoing: &mpsc::Sender<String>,
        policy_refusal: &PolicyRefusal,
    ) {
        self.record_audit(&policy_refusal.audit_entry(method, run_id_for_audit))
            .await;
        let _ = outgoing
            .send(refusal(
                id,
                &SETTING_LOCKED,
                policy_refusal.message(),
                &policy_refusal.details(),
            ))
            .await;
    }

    async fn read_state_file_domains(&self, method: &str, params: &Value) -> StateFileDomains {
        let paths = state_file_paths_from_params(method, params);
        if paths.is_empty() {
            return StateFileDomains::new();
        }
        self.owner
            .blocking(move || {
                let mut map = StateFileDomains::new();
                for path in paths {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "it runs on the tasks module's blocking policy"
                    )]
                    if let Ok(text) = std::fs::read_to_string(&path)
                        && let Some(domains) = extract_domains_from_state_file_text(&text)
                    {
                        map.insert(path, domains);
                    }
                }
                map
            })
            .await
    }

    async fn record_audit(&self, entry: &Value) {
        tracing::warn!(audit = %entry, "cloud cookie-replay audit");
        let Some(path) = self.audit_log.clone() else {
            return;
        };
        let line = format!("{entry}\n");
        self.owner
            .blocking(move || {
                use std::io::Write as _;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it runs on the tasks module's blocking policy"
                )]
                if let Some(parent) = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    && let Err(error) = std::fs::create_dir_all(parent)
                {
                    tracing::error!(
                        path = %parent.display(),
                        %error,
                        "failed to create Cloud Audit log directory"
                    );
                    return;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it runs on the tasks module's blocking policy"
                )]
                match std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
                    Ok(mut file) => {
                        if let Err(error) = file.write_all(line.as_bytes()) {
                            tracing::error!(
                                path = %path.display(),
                                %error,
                                "failed to write Cloud Audit log entry"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::error!(
                            path = %path.display(),
                            %error,
                            "failed to open Cloud Audit log file"
                        );
                    }
                }
            })
            .await;
    }

    /// The engine of `product` that answers what names no run, started the
    /// first time; a concurrent first call waits for that start alone.
    async fn default_engine(&self, product: Product) -> io::Result<Arc<Engine>> {
        let slot = match product {
            Product::Collie => &self.defaults[0],
            Product::Foxhound => &self.defaults[1],
        };
        slot.get_or_try_init(|| self.engines.start(product))
            .await
            .map(Arc::clone)
    }

    /// A start, `method` with `params` from `client`: on the engine of the
    /// run its Run ID names, or of the start of that ID already under way,
    /// or else on a new engine of the Product the routing rule picks.
    /// Routes the start call over `client`'s own link (`link_for`) rather than
    /// `engine.stdio` so a shared `run_id` preserves each Client's relayed
    /// surface, Connection settings, per-call `_meta`, and exact request ID
    /// for `$/cancel` (ADR 0092).
    async fn start(
        &self,
        method: &str,
        params: Value,
        id: &Value,
        peer: &RelayPeer<'_>,
        cancel: &CancellationToken,
    ) -> io::Result<Value> {
        let named = params["run_id"].as_str().map(ToOwned::to_owned);
        let Some(state_file_domains) =
            race_cancel_value(cancel, self.read_state_file_domains(method, &params)).await
        else {
            return Err(connection_aborted());
        };
        let tracked = match self
            .policy
            .lock()
            .await
            .check_start(&params, &state_file_domains)
        {
            Ok(tracked) => tracked,
            Err(policy_refusal) => {
                self.record_audit(&policy_refusal.audit_entry(method, named.as_deref()))
                    .await;
                return Ok(policy_refusal_value(&policy_refusal));
            }
        };
        let slot = match &named {
            Some(run_id) => Some(self.index.lock().await.reserve(run_id)),
            None => None,
        };
        let product = product_for_run(&RunStart {
            known_run: slot
                .as_ref()
                .and_then(|slot| slot.get())
                .map(|engine| engine.product()),
            starter: Starter::Client {
                needs: peer.client.needs,
            },
            recipe: recipe_product(&params),
            target: Target::default(),
        });
        if !self.engines.runs(product) {
            if let (Some(run_id), Some(slot)) = (&named, &slot) {
                self.index.lock().await.release(run_id, slot);
            }
            return Ok(no_foxhound_for_start(&params));
        }
        let start = || self.engines.start(product);
        let engine = match &slot {
            Some(slot) => slot.get_or_try_init(start).await.map(Arc::clone),
            None => start().await,
        };
        let answered = match engine {
            Ok(engine) => match race_cancel_err(
                cancel,
                link_for(&engine, peer.client, peer.links, peer.outgoing, cancel),
            )
            .await
            {
                Ok(link) => {
                    let reply =
                        race_cancel_err(cancel, link.call_with_id(id.clone(), method, params))
                            .await;
                    drop(link);
                    reply.map(|answered| (engine, answered))
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        let mut index = self.index.lock().await;
        let started = answered
            .as_ref()
            .ok()
            .and_then(|(engine, answered)| Some((engine, answered["result"]["run_id"].as_str()?)));
        let started_run = started.map(|(engine, run_id)| (Arc::clone(engine), run_id.to_owned()));
        match (started, &named, &slot) {
            (Some((engine, run_id)), _, _) => {
                index.insert(run_id, engine);
                tracing::info!(run_id, product = product.name(), "a run started");
            }
            (None, Some(run_id), Some(slot)) => index.release(run_id, slot),
            (None, _, _) => {}
        }
        drop(index);
        if let Some((engine, run_id)) = started_run
            && let Some(refusal) = self
                .commit_started_run(&engine, method, &run_id, tracked)
                .await
        {
            return Ok(refusal);
        }
        answered.map(|(_, answered)| answered)
    }

    async fn commit_started_run(
        &self,
        engine: &Engine,
        method: &str,
        run_id: &str,
        tracked: TrackedRun,
    ) -> Option<Value> {
        let commit_err = {
            let mut policy = self.policy.lock().await;
            match policy.check_run_commit(run_id, "run_start", &tracked) {
                Ok(()) => {
                    policy.record_run(run_id.to_owned(), tracked);
                    None
                }
                Err(policy_refusal) => {
                    policy.record_revoked_run(
                        run_id.to_owned(),
                        tracked,
                        policy_refusal.domain.clone(),
                    );
                    Some(policy_refusal)
                }
            }
        };
        let policy_refusal = commit_err?;
        teardown_call(
            engine,
            RUN_STOP.name,
            json!({ "run_id": run_id }),
            "TOCTOU Run teardown",
        )
        .await;
        self.record_audit(&policy_refusal.audit_entry(method, Some(run_id)))
            .await;
        Some(policy_refusal_value(&policy_refusal))
    }

    /// `run.list`: the rows of every run the index holds, from the engines
    /// that own them, filtered as `params` asks, over `client`'s own link.
    async fn run_list(
        &self,
        params: Value,
        peer: &RelayPeer<'_>,
        cancel: &CancellationToken,
    ) -> io::Result<Value> {
        let engines = self.index.lock().await.engines();
        let mut rows = Vec::new();
        for engine in engines {
            let link = race_cancel_err(
                cancel,
                link_for(&engine, peer.client, peer.links, peer.outgoing, cancel),
            )
            .await?;
            let answered =
                race_cancel_err(cancel, link.call(RUN_LIST.name, params.clone())).await?;
            drop(link);
            if answered.get("error").is_some() {
                return Ok(answered);
            }
            let index = self.index.lock().await;
            rows.extend(
                answered["result"]["runs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|row| row["run_id"].as_str().is_some_and(|id| index.holds(id)))
                    .cloned(),
            );
        }
        Ok(json!({"jsonrpc": "2.0", "result": {"runs": rows}}))
    }
}

/// Owned handles for a single Client WebSocket passed into spawned tasks.
struct OwnedPeer {
    client: Client,
    links: Links,
    outgoing: mpsc::Sender<String>,
}

impl OwnedPeer {
    fn as_ref(&self) -> RelayPeer<'_> {
        RelayPeer {
            client: &self.client,
            links: &self.links,
            outgoing: &self.outgoing,
        }
    }
}

/// Shared handles for a single Client WebSocket being relayed.
struct RelayPeer<'a> {
    client: &'a Client,
    links: &'a Links,
    outgoing: &'a mpsc::Sender<String>,
}

fn connection_aborted() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "client WebSocket closed")
}

/// Awaits `fut`, returning `None` immediately when `cancel` triggers first.
async fn race_cancel_value<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        value = fut => Some(value),
    }
}

/// Awaits `fut`, returning `Ok(None)` immediately when `cancel` triggers first.
async fn race_cancel<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<Option<T>> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Ok(None),
        res = fut => res.map(Some),
    }
}

/// Like [`race_cancel`], mapping cancellation to `ConnectionAborted` so
/// callers that reserve state (such as `start`'s run-index slot) unwind.
async fn race_cancel_err<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<T> {
    race_cancel(cancel, fut)
        .await?
        .ok_or_else(connection_aborted)
}

/// Methods whose params are checked by Goodfetch Cloud's cookie-replay boundary
/// before forwarding.
fn is_cookie_replay_guarded(method: &str) -> bool {
    method == RUN_NEW_SESSION.name
        || method == RUN_NEW_PAGE.name
        || method == SESSION_NEW_PAGE.name
        || method == RUN_RESUME.name
        || method == IDENTITY_IMPORT.name
        || method == SESSION_ADD_COOKIES.name
        || method == SESSION_SAVE_IDENTITY.name
        || method == SESSION_CLOSE.name
}

enum GuardAction {
    OpenSession {
        run_id: String,
        domains: Vec<String>,
        is_default: bool,
    },
    SessionPage {
        run_id: Option<String>,
    },
    Resume {
        run_id: String,
        tracked: TrackedRun,
    },
    IdentityImport {
        name: String,
        domains: Vec<String>,
    },
    AddCookies {
        session_id: String,
        domains: Vec<String>,
    },
    CloseSession {
        session_id: String,
    },
    None,
}

type Links = Arc<Mutex<BTreeMap<u64, Arc<OnceCell<Arc<Line>>>>>>;

async fn link_for(
    engine: &Arc<Engine>,
    client: &Client,
    links: &Links,
    outgoing: &mpsc::Sender<String>,
    cancel: &CancellationToken,
) -> io::Result<Arc<Line>> {
    let cell = {
        let mut links = links.lock().await;
        if cancel.is_cancelled() {
            return Err(connection_aborted());
        }
        Arc::clone(
            links
                .entry(engine.number())
                .or_insert_with(|| Arc::new(OnceCell::new())),
        )
    };
    let line = cell
        .get_or_try_init(|| async {
            engine
                .link(&client.relayed, outgoing.clone())
                .await
                .map(Arc::new)
        })
        .await?;
    if cancel.is_cancelled() {
        return Err(connection_aborted());
    }
    Ok(Arc::clone(line))
}

/// What the gateway keeps of a Client's `hello`.
#[derive(Clone)]
struct Client {
    needs: Product,
    relayed: Arc<Relayed>,
}
/// The Product a start's Recipe manifest names, when `params` carries one.
fn recipe_product(params: &Value) -> Option<Product> {
    let product = params.get("recipe")?.get("product")?.as_str()?;
    Product::ALL
        .into_iter()
        .find(|candidate| candidate.as_str() == product)
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::catalog::Product;
    use serde_json::json;

    use super::recipe_product;

    #[test]
    fn recipe_product_reads_known_manifest_products_and_ignores_others() {
        assert_eq!(
            recipe_product(&json!({ "recipe": { "product": "foxhound" } })),
            Some(Product::Foxhound)
        );
        assert_eq!(
            recipe_product(&json!({ "recipe": { "product": "collie" } })),
            Some(Product::Collie)
        );
        assert_eq!(recipe_product(&json!({})), None);
        assert_eq!(recipe_product(&json!({ "recipe": null })), None);
        assert_eq!(
            recipe_product(&json!({ "recipe": { "product": "unknown" } })),
            None
        );
    }
}
