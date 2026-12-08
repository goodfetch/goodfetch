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

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::CallError;
use goodfetch_engine::endpoint::same_token;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::rpc::version_refusal;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_protocol::audit::RefusalReason;
use goodfetch_protocol::catalog::{ErrorCodeDefinition, PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::{
    CANCEL, EngineInstance, HELLO, HelloParams, HelloResult, NOT_IN_PRODUCT, NotInProductDetails,
    PROTOCOL_VERSION_UNSUPPORTED,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::identity::IDENTITY_IMPORT;
use goodfetch_protocol::page::session::{RUN_NEW_SESSION, SESSION_CLOSE, SESSION_SAVE_IDENTITY};
use goodfetch_protocol::page::storage::SESSION_ADD_COOKIES;
use goodfetch_protocol::routing::{RunStart, Starter, Target, product_for_run};
use goodfetch_protocol::run::{RUN_LIST, RUN_START, RUN_STOP};
use goodfetch_protocol::settings::SETTING_LOCKED;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OnceCell, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::cookie_replay::{
    CookieReplayPolicy, PolicyRefusal, extract_domains_from_state_file_text,
    state_file_path_from_params,
};
use crate::engines::{Engine, Engines, Line, Relayed, version};
use crate::index::RunIndex;
use crate::sync::AsyncMutex as Mutex;

/// The operations that start a run, each on an engine of the Product the
/// routing rule picks — Foxhound for a Recipe that names Foxhound, else the
/// Client's for a new run: `run.start`, and a crawl's start, which only
/// Foxhound carries. The rule reads a start's target only for a starter the
/// gateway never has, a Schedule or Goodfetch Cloud (ADR 0096), so the
/// gateway names none.
const STARTS: [&str; 2] = [RUN_START.name, "crawl.start"];
/// The gateway's WebSocket listener, as its log records name it: no
/// listener of an engine's endpoint table (ADR 0067), which the Stub
/// gateway is not in.
const LISTENER: &str = "stub_gateway";
/// How many messages wait for a Client's socket before senders wait.
const OUTGOING: usize = 256;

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
    /// # Errors
    ///
    /// When `domain` is empty or invalid.
    pub(crate) async fn revoke_domain(&self, domain: &str, reason: &str) -> Result<Value, String> {
        let impact = self.policy.lock().await.revoke_domain(domain, reason)?;
        let mut closed_sessions = Vec::new();
        for (session_id, run_id) in &impact.sessions {
            let engine = self.index.lock().await.owner(run_id);
            if let Some(engine) = engine {
                let _ = engine
                    .call(SESSION_CLOSE.name, json!({ "session_id": session_id }))
                    .await;
            }
            closed_sessions.push(session_id.clone());
        }
        let mut stopped_runs = Vec::new();
        for run_id in &impact.runs {
            let engine = self.index.lock().await.owner(run_id);
            if let Some(engine) = engine {
                let _ = engine
                    .call(RUN_STOP.name, json!({ "run_id": run_id }))
                    .await;
            }
            stopped_runs.push(run_id.clone());
        }
        let audit_entry = json!({
            "event": "cloud_domain_revoked",
            "domain": impact.domain,
            "reason": impact.reason,
            "terminated_sessions": closed_sessions,
            "terminated_runs": stopped_runs,
        });
        self.record_audit(&audit_entry).await;
        Ok(json!({
            "domain": impact.domain,
            "revoked": true,
            "terminated_sessions": closed_sessions,
            "terminated_runs": stopped_runs,
        }))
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
        owner.spawn(async move {
            while let Some(text) = sending.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        });
        let Some(client) = self.opened(&mut stream, &outgoing).await else {
            return;
        };
        let mut links: BTreeMap<u64, Line> = BTreeMap::new();
        while let Some(Ok(message)) = stream.next().await {
            let text = match message {
                Message::Text(text) => text.to_string(),
                Message::Close(_) => break,
                _ => continue,
            };
            let Ok(request) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let id = request.get("id").cloned();
            match (request["method"].as_str(), id) {
                (Some(method), Some(id)) if method == RUN_LIST.name => {
                    let (gateway, outgoing) = (Arc::clone(&self), outgoing.clone());
                    owner.spawn(async move {
                        let answer = gateway.run_list(request["params"].clone()).await;
                        let _ = outgoing.send(replied(answer, &id)).await;
                    });
                }
                (Some(method), Some(id)) if STARTS.contains(&method) => {
                    let (gateway, outgoing) = (Arc::clone(&self), outgoing.clone());
                    let method = method.to_owned();
                    owner.spawn(async move {
                        let answer = gateway
                            .start(&method, request["params"].clone(), client)
                            .await;
                        let _ = outgoing.send(replied(answer, &id)).await;
                    });
                }
                (Some(CANCEL), _) => {
                    for link in links.values() {
                        let _ = link.send(&text).await;
                    }
                }
                (Some(method), Some(id)) if is_cookie_replay_guarded(method) => {
                    if let Err(error) = self
                        .guarded_call(
                            method,
                            &request["params"],
                            &id,
                            client,
                            &mut links,
                            &outgoing,
                        )
                        .await
                    {
                        let _ = outgoing
                            .send(failure(
                                &id,
                                ProtocolFailure::InternalError,
                                &error.to_string(),
                            ))
                            .await;
                    }
                }
                (_, id) => {
                    let forwarded = self
                        .forward(&request, &text, client, &mut links, &outgoing)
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
            relayed: Relayed {
                surface: hello.surface,
                form: hello.form,
                log_level: hello.log_level,
            },
        })
    }

    /// Sends `text` to the engine `request` belongs to, over the Client's
    /// own Connection to it, opened the first time.
    async fn forward(
        &self,
        request: &Value,
        text: &str,
        client: Client,
        links: &mut BTreeMap<u64, Line>,
        outgoing: &mpsc::Sender<String>,
    ) -> io::Result<()> {
        let engine = self.engine_for_params(&request["params"], client).await?;
        let link = link_for(&engine, client, links, outgoing).await?;
        link.send(text).await
    }

    /// Resolves the owning engine for `params` (by `run_id`, `run`, or tracked
    /// `session_id`), falling back to the default engine for `client.needs`.
    async fn engine_for_params(&self, params: &Value, client: Client) -> io::Result<Arc<Engine>> {
        let named = match named_run(params) {
            Some(run_id) => Some(run_id.to_owned()),
            None => match params["session_id"].as_str() {
                Some(session_id) => self
                    .policy
                    .lock()
                    .await
                    .run_of_session(session_id)
                    .map(ToOwned::to_owned),
                None => None,
            },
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
    /// session/identity operations, updates active Session/Saved-identity
    /// tracking upon success, and returns the exact engine reply to `outgoing`.
    async fn guarded_call(
        &self,
        method: &str,
        params: &Value,
        id: &Value,
        client: Client,
        links: &mut BTreeMap<u64, Line>,
        outgoing: &mpsc::Sender<String>,
    ) -> io::Result<()> {
        let state_file_domains = self.read_state_file_domains(method, params).await;
        let run_id_for_audit = named_run(params).map(ToOwned::to_owned);
        let outcome = {
            let policy = self.policy.lock().await;
            match method {
                m if m == RUN_NEW_SESSION.name => {
                    let run_id = params["run_id"].as_str().unwrap_or_default();
                    policy
                        .check_new_session(run_id, params, state_file_domains.as_deref())
                        .map(|domains| GuardAction::NewSession {
                            run_id: run_id.to_owned(),
                            domains,
                        })
                }
                m if m == IDENTITY_IMPORT.name => policy
                    .check_identity_import(params, state_file_domains.as_deref())
                    .map(|(name, domains)| GuardAction::SavedIdentity { name, domains }),
                m if m == SESSION_ADD_COOKIES.name => {
                    let session_id = params["session_id"].as_str().unwrap_or_default();
                    policy.check_add_cookies(session_id, params).map(|domains| {
                        GuardAction::AddCookies {
                            session_id: session_id.to_owned(),
                            domains,
                        }
                    })
                }
                m if m == SESSION_SAVE_IDENTITY.name => {
                    let session_id = params["session_id"].as_str().unwrap_or_default();
                    policy
                        .check_save_identity(session_id, params)
                        .map(|(name, domains)| GuardAction::SavedIdentity { name, domains })
                }
                m if m == SESSION_CLOSE.name => Ok(GuardAction::CloseSession {
                    session_id: params["session_id"].as_str().unwrap_or_default().to_owned(),
                }),
                _ => Ok(GuardAction::None),
            }
        };

        let action = match outcome {
            Ok(action) => action,
            Err(policy_refusal) => {
                self.record_audit(&policy_refusal.audit_entry(method, run_id_for_audit.as_deref()))
                    .await;
                let _ = outgoing
                    .send(refusal(
                        id,
                        &SETTING_LOCKED,
                        policy_refusal.message(),
                        &policy_refusal.details(),
                    ))
                    .await;
                return Ok(());
            }
        };

        let engine = self.engine_for_params(params, client).await?;
        let link = link_for(&engine, client, links, outgoing).await?;
        let answered = link.call(method, params.clone()).await?;
        if answered.get("result").is_some() {
            let mut policy = self.policy.lock().await;
            match action {
                GuardAction::NewSession { run_id, domains } => {
                    if let Some(session_id) = answered["result"]["session_id"].as_str() {
                        policy.record_session(session_id.to_owned(), run_id, domains);
                    }
                }
                GuardAction::SavedIdentity { name, domains } => {
                    policy.record_saved_identity(name, domains);
                }
                GuardAction::AddCookies {
                    session_id,
                    domains,
                } => {
                    policy.record_session_domains(&session_id, domains);
                }
                GuardAction::CloseSession { session_id } => {
                    policy.remove_session(&session_id);
                }
                GuardAction::None => {}
            }
        }
        let _ = outgoing.send(replied(Ok(answered), id)).await;
        Ok(())
    }

    async fn read_state_file_domains(&self, method: &str, params: &Value) -> Option<Vec<String>> {
        let path = state_file_path_from_params(method, params)?;
        let text = self
            .owner
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it runs on the tasks module's blocking policy"
                )]
                std::fs::read_to_string(path).ok()
            })
            .await?;
        extract_domains_from_state_file_text(&text)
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
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it runs on the tasks module's blocking policy"
                )]
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = file.write_all(line.as_bytes());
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
        slot.get_or_try_init(|| self.engines.start(product, None))
            .await
            .map(Arc::clone)
    }

    /// A start, `method` with `params` from `client`: on the engine of the
    /// run its Run ID names, or of the start of that ID already under way,
    /// or else on a new engine of the Product the routing rule picks.
    async fn start(&self, method: &str, params: Value, client: Client) -> io::Result<Value> {
        let named = params["run_id"].as_str().map(ToOwned::to_owned);
        let state_file_domains = self.read_state_file_domains(method, &params).await;
        let tracked = match self
            .policy
            .lock()
            .await
            .check_start(&params, state_file_domains.as_deref())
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
                needs: client.needs,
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
        let start = || self.engines.start(product, Some(client.relayed));
        let engine = match &slot {
            Some(slot) => slot.get_or_try_init(start).await.map(Arc::clone),
            None => start().await,
        };
        let answered = match engine {
            Ok(engine) => engine
                .call(method, params)
                .await
                .map(|answered| (engine, answered)),
            Err(error) => Err(error),
        };
        let mut index = self.index.lock().await;
        let started = answered
            .as_ref()
            .ok()
            .and_then(|(engine, answered)| Some((engine, answered["result"]["run_id"].as_str()?)));
        let started_run_id = started.map(|(_, run_id)| run_id.to_owned());
        match (started, &named, &slot) {
            (Some((engine, run_id)), _, _) => {
                index.insert(run_id, engine);
                tracing::info!(run_id, product = product.name(), "a run started");
            }
            (None, Some(run_id), Some(slot)) => index.release(run_id, slot),
            (None, _, _) => {}
        }
        drop(index);
        if let Some(run_id) = started_run_id {
            self.policy.lock().await.record_run(run_id, tracked);
        }
        answered.map(|(_, answered)| answered)
    }

    /// `run.list`: the rows of every run the index holds, from the engines
    /// that own them, filtered as `params` asks.
    async fn run_list(&self, params: Value) -> io::Result<Value> {
        let engines = self.index.lock().await.engines();
        let mut rows = Vec::new();
        for engine in engines {
            let answered = engine.call(RUN_LIST.name, params.clone()).await?;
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

/// Methods whose params are checked by Goodfetch Cloud's cookie-replay boundary
/// before forwarding.
fn is_cookie_replay_guarded(method: &str) -> bool {
    method == RUN_NEW_SESSION.name
        || method == IDENTITY_IMPORT.name
        || method == SESSION_ADD_COOKIES.name
        || method == SESSION_SAVE_IDENTITY.name
        || method == SESSION_CLOSE.name
}

enum GuardAction {
    NewSession {
        run_id: String,
        domains: Vec<String>,
    },
    SavedIdentity {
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

async fn link_for<'a>(
    engine: &Arc<Engine>,
    client: Client,
    links: &'a mut BTreeMap<u64, Line>,
    outgoing: &mpsc::Sender<String>,
) -> io::Result<&'a mut Line> {
    match links.entry(engine.number()) {
        Entry::Occupied(link) => Ok(link.into_mut()),
        Entry::Vacant(slot) => {
            Ok(slot.insert(engine.link(client.relayed, outgoing.clone()).await?))
        }
    }
}

fn policy_refusal_value(policy_refusal: &PolicyRefusal) -> Value {
    let error = CallError::new(
        &SETTING_LOCKED,
        policy_refusal.message(),
        &policy_refusal.details(),
    )
    .to_error_object();
    json!({"jsonrpc": "2.0", "id": Value::Null, "error": error})
}

/// What the gateway keeps of a Client's `hello`.
#[derive(Clone, Copy)]
struct Client {
    needs: Product,
    relayed: Relayed,
}

/// `not_in_product` to a Foxhound Client's `hello` on a gateway that cannot
/// run Foxhound's engine, as its own Product, Collie, refuses it.
fn no_foxhound(id: &Value) -> String {
    let details = NotInProductDetails {
        product: Product::Collie,
        product_version: version(),
        needs: Product::Foxhound,
        requested: None,
        fix: "Connect needing Collie, or to a gateway that runs Foxhound's engine.".to_owned(),
        install: None,
        handover: false,
        recipe: None,
    };
    refusal(
        id,
        &NOT_IN_PRODUCT,
        "This gateway runs no Foxhound engine, and this Client needs Foxhound.".to_owned(),
        &details,
    )
}

/// The Product a start's Recipe manifest names, when `params` carries one.
fn recipe_product(params: &Value) -> Option<Product> {
    let product = params.get("recipe")?.get("product")?.as_str()?;
    Product::ALL
        .into_iter()
        .find(|candidate| candidate.as_str() == product)
}

/// `not_in_product` to a start that routes to Foxhound on a gateway that
/// cannot run Foxhound's engine, as its own Product, Collie, refuses it.
fn no_foxhound_for_start(params: &Value) -> Value {
    let requested = params
        .get("recipe")
        .and_then(|recipe| recipe.get("name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let message = match &requested {
        Some(name) => {
            format!("This gateway runs no Foxhound engine, and the Recipe `{name}` needs Foxhound.")
        }
        None => "This gateway runs no Foxhound engine, and this start needs Foxhound.".to_owned(),
    };
    let details = NotInProductDetails {
        product: Product::Collie,
        product_version: version(),
        needs: Product::Foxhound,
        requested,
        fix: "Connect to a gateway that runs Foxhound's engine.".to_owned(),
        install: None,
        handover: false,
        recipe: None,
    };
    refusal_value(&Value::Null, &NOT_IN_PRODUCT, message, &details)
}

/// The gateway's own refusal of the request `id` with `code`, as JSON.
fn refusal_value(
    id: &Value,
    code: &'static ErrorCodeDefinition,
    message: String,
    details: &impl Serialize,
) -> Value {
    let error = CallError::new(code, message, details).to_error_object();
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

/// The gateway's own refusal of the request `id` with `code`.
fn refusal(
    id: &Value,
    code: &'static ErrorCodeDefinition,
    message: String,
    details: &impl Serialize,
) -> String {
    refusal_value(id, code, message, details).to_string()
}

/// The Run ID a call's params name, as `run_id` or `run`.
fn named_run(params: &Value) -> Option<&str> {
    params["run_id"].as_str().or_else(|| params["run"].as_str())
}

/// `answer`, an engine's whole reply or the gateway's own, sent as the
/// reply to the Client's request `id`.
fn replied(answer: io::Result<Value>, id: &Value) -> String {
    match answer {
        Ok(mut answered) => {
            answered["id"] = id.clone();
            answered.to_string()
        }
        Err(error) => failure(id, ProtocolFailure::InternalError, &error.to_string()),
    }
}

/// A JSON-RPC failure the gateway itself answers.
fn failure(id: &Value, failure: ProtocolFailure, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": failure.code(), "message": message}})
        .to_string()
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
