//! The remaining Collie Plugin kinds for SDK handlers and process Plugins
//! (ADRs 0033, 0101, 0104 and 0129; issues 3400 and 1354):
//! Browser backend (`browser`), Model provider (`model`), Decision provider
//! (`decision`), Challenge solver (`challenge`), Proxy provider (`proxy`),
//! Search provider (`search`), and Code source (`code`).
//!
//! Together with [`super::extractor`], [`super::secret`], and
//! [`super::notification`], these cover every Collie Plugin kind that a
//! program may register on `connect()` (everything except Foxhound's `fetch`,
//! `sink`, and `hook`).

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, PluginKind, PluginMethod, ProtocolVersion,
    Setting, Stability, ValueKind, schema_of,
};
use crate::model::MODEL_UNAVAILABLE;
use crate::page::proxy::{PROXY_PROVIDER, PROXY_PROVIDER_UNAVAILABLE};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

fn none() -> Value {
    Value::Null
}

/// Shared detail payload for a Plugin kind's `<kind>_handler_failed` Error
/// code when an SDK handler raises a non-`GoodfetchError` (ADR 0104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginHandlerFailedDetails {
    /// The registered SDK handler's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: String,
    /// The exception's type name (`BoxError` or `panic` from Rust, ADR 0109).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_type: Option<String>,
    /// The exception's message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_message: Option<String>,
    /// The stack trace frames in the program's code; empty from Rust.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_stack: Option<String>,
}

/// Shared detail payload for a Plugin kind's unreachable Error code when an
/// SDK handler call is dropped unanswered or no handler is registered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginHandlerUnavailableDetails {
    /// The registered handler or Plugin name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: String,
}

// ---------------------------------------------------------------------------
// 1. Browser backend (`browser`, chosen by `browser.backend`)
// ---------------------------------------------------------------------------

/// The Browser backend's method, its wire name with its kind's.
pub const BROWSER_LAUNCH: &str = "browser.launch";

/// `browser.backend` (ADRs 0033 and 0104).
pub const BROWSER_BACKEND: Setting = Setting {
    name: "browser.backend",
    description: "The Browser backend supplying a Session's browser: `chromium` (the built-in default), an installed Browser backend Plugin, or an SDK handler registered on `connect()`. None by default (`chromium`).",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::NotByRecipeOrModel,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `browser.launch` sends a Browser backend Plugin or SDK handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BrowserLaunchParams {
    /// The Session ID requesting a browser.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: String,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Browser backend Plugin or SDK handler answers to `browser.launch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserLaunchResult {
    /// The CDP WebSocket URL of the supplied browser.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub cdp_url: String,
}

/// What `browser_handler_failed` details.
pub type BrowserHandlerFailedDetails = PluginHandlerFailedDetails;

/// What `browser_backend_unavailable` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BrowserBackendUnavailableDetails {
    /// The Browser backend's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backend: String,
}

/// A Browser backend SDK handler that failed with an exception (ADR 0104).
pub const BROWSER_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "browser_handler_failed",
    description: "The Browser backend SDK handler `browser.backend` names raised an exception or answered `browser.launch` with an invalid shape. Fix the handler, or choose another Browser backend.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Browser backend that no one answers for (ADR 0104).
pub const BROWSER_BACKEND_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "browser_backend_unavailable",
    description: "No one answers for the Browser backend `browser.backend` names: its Plugin cannot start, or its SDK handler left the call unanswered.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Browser backend Plugin kind.
pub const BROWSER_BACKEND_KIND: PluginKind = PluginKind {
    name: "browser",
    description: "Supplies a Session's browser in place of the built-in browser launcher.",
    methods: &[PluginMethod {
        name: "launch",
        description: "Launches or allocates a browser for a Session and returns its CDP URL.",
        params: schema_of::<BrowserLaunchParams>,
        result: schema_of::<BrowserLaunchResult>,
    }],
    chosen_by: Some(&BROWSER_BACKEND),
    sdk_option: Some("browser_backends"),
    sdk_builder: Some("browser_backend"),
    sdk_stream: None,
    handler_failed: Some(&BROWSER_HANDLER_FAILED),
    unavailable: Some(&BROWSER_BACKEND_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// 2. Model provider (`model`, chosen by a Model reference)
// ---------------------------------------------------------------------------

/// The Model provider's method, its wire name with its kind's.
pub const MODEL_COMPLETE: &str = "model.complete";

/// What `model.complete` sends a Model provider Plugin or SDK handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelCompleteParams {
    /// The model name within this provider (the `<model>` part of `<provider>/<model>`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub model: String,
    /// The prompt text for the model call.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub prompt: String,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Model provider Plugin or SDK handler answers to `model.complete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelCompleteResult {
    /// The generated response text.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
    /// Input token count, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub input_tokens: Option<u64>,
    /// Output token count, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub output_tokens: Option<u64>,
}

/// What `model_handler_failed` details.
pub type ModelHandlerFailedDetails = PluginHandlerFailedDetails;

/// A Model provider SDK handler that failed with an exception (ADRs 0101 and 0104).
pub const MODEL_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "model_handler_failed",
    description: "The Model provider SDK handler raised an exception or answered `model.complete` with an invalid shape. Fix the handler, or choose another model.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Model provider Plugin kind.
pub const MODEL_PROVIDER_KIND: PluginKind = PluginKind {
    name: "model",
    description: "Answers model calls for Model references naming this provider.",
    methods: &[PluginMethod {
        name: "complete",
        description: "Runs one model completion request and returns its text and optional token counts.",
        params: schema_of::<ModelCompleteParams>,
        result: schema_of::<ModelCompleteResult>,
    }],
    chosen_by: None,
    sdk_option: Some("model_providers"),
    sdk_builder: Some("model_provider"),
    sdk_stream: None,
    handler_failed: Some(&MODEL_HANDLER_FAILED),
    unavailable: Some(&MODEL_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// 3. Decision provider (`decision`)
// ---------------------------------------------------------------------------

/// The Decision provider's method, its wire name with its kind's.
pub const DECISION_DECIDE: &str = "decision.decide";

/// What `decision.decide` sends a Decision provider Plugin or SDK handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionDecideParams {
    /// The decision prompt.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub prompt: String,
    /// The candidate options to choose from.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub options: Vec<String>,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Decision provider Plugin or SDK handler answers to `decision.decide`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionDecideResult {
    /// The chosen option.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub choice: String,
    /// Optional explanation of the choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
}

/// What `decision_handler_failed` details.
pub type DecisionHandlerFailedDetails = PluginHandlerFailedDetails;

/// What `decision_provider_unavailable` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionProviderUnavailableDetails {
    /// The Decision provider's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub provider: String,
}

/// A Decision provider SDK handler that failed with an exception (ADR 0104).
pub const DECISION_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "decision_handler_failed",
    description: "The Decision provider SDK handler raised an exception or answered `decision.decide` with an invalid shape. Fix the handler.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Decision provider that no one answers for (ADR 0104).
pub const DECISION_PROVIDER_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "decision_provider_unavailable",
    description: "No one answers for the named Decision provider: its Plugin cannot start, or its SDK handler left the call unanswered.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Decision provider Plugin kind.
pub const DECISION_PROVIDER_KIND: PluginKind = PluginKind {
    name: "decision",
    description: "Picks one of several options for a decision step.",
    methods: &[PluginMethod {
        name: "decide",
        description: "Chooses one option from the candidate list.",
        params: schema_of::<DecisionDecideParams>,
        result: schema_of::<DecisionDecideResult>,
    }],
    chosen_by: None,
    sdk_option: Some("decision_providers"),
    sdk_builder: Some("decision_provider"),
    sdk_stream: None,
    handler_failed: Some(&DECISION_HANDLER_FAILED),
    unavailable: Some(&DECISION_PROVIDER_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// 4. Challenge solver (`challenge`, chosen by `challenge.solver`)
// ---------------------------------------------------------------------------

/// The Challenge solver's method, its wire name with its kind's.
pub const CHALLENGE_SOLVE: &str = "challenge.solve";

/// `challenge.solver` (ADRs 0033 and 0104).
pub const CHALLENGE_SOLVER: Setting = Setting {
    name: "challenge.solver",
    description: "The Challenge solver handling page Challenges: an installed Challenge solver Plugin or an SDK handler registered on `connect()`. None by default.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::NotByRecipeOrModel,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `challenge.solve` sends a Challenge solver Plugin or SDK handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChallengeSolveParams {
    /// The URL where the challenge appeared.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The challenge kind identifier.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: String,
    /// The Session ID holding the challenged page, when available (ADR 0033).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: Option<String>,
    /// The Page ID of the challenged page, when available (ADR 0033).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: Option<String>,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Challenge solver Plugin or SDK handler answers to `challenge.solve`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengeSolveResult {
    /// Whether the challenge was solved. The engine still verifies clearance
    /// through the Page check before declaring the challenge passed (ADR 0033).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub solved: bool,
    /// Optional token produced by solving the challenge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub token: Option<String>,
    /// Whether the solver asks the engine to hand over to a Human pause
    /// (ADR 0033). Mutually exclusive with `solved = true`. Before opening a
    /// Human pause, the engine re-checks that the page is still the challenged
    /// one and refuses with `needs_human_refused` if the page moved or no
    /// longer matches.
    #[serde(default, skip_serializing_if = "crate::plugin::approvals::is_false")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub needs_human: bool,
    /// Optional short reason explaining why the solver could not clear the
    /// challenge or why it requested a Human pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
}

/// What `challenge_handler_failed` details.
pub type ChallengeHandlerFailedDetails = PluginHandlerFailedDetails;

/// What `challenge_solver_unavailable` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChallengeSolverUnavailableDetails {
    /// The Challenge solver's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub solver: String,
}

/// A Challenge solver SDK handler that failed with an exception (ADR 0104).
pub const CHALLENGE_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "challenge_handler_failed",
    description: "The Challenge solver SDK handler `challenge.solver` names raised an exception or answered `challenge.solve` with an invalid shape. Fix the handler.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Challenge solver that no one answers for (ADR 0104).
pub const CHALLENGE_SOLVER_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "challenge_solver_unavailable",
    description: "No one answers for the Challenge solver `challenge.solver` names: its Plugin cannot start, or its SDK handler left the call unanswered.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Challenge solver Plugin kind.
pub const CHALLENGE_SOLVER_KIND: PluginKind = PluginKind {
    name: "challenge",
    description: "Solves a page Challenge when `challenge.solver` chooses it.",
    methods: &[PluginMethod {
        name: "solve",
        description: "Attempts to solve one page Challenge and returns its outcome.",
        params: schema_of::<ChallengeSolveParams>,
        result: schema_of::<ChallengeSolveResult>,
    }],
    chosen_by: Some(&CHALLENGE_SOLVER),
    sdk_option: Some("challenge_solvers"),
    sdk_builder: Some("challenge_solver"),
    sdk_stream: None,
    handler_failed: Some(&CHALLENGE_HANDLER_FAILED),
    unavailable: Some(&CHALLENGE_SOLVER_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// 5. Proxy provider (`proxy`, chosen by `proxy.provider`)
// ---------------------------------------------------------------------------

/// The Proxy provider's method, its wire name with its kind's.
pub const PROXY_ACQUIRE: &str = "proxy.acquire";

/// What `proxy.acquire` sends a Proxy provider Plugin or SDK handler
/// (ADRs 0021, 0104 and 0129; issue 1354): `{ session_id, domain, replacing }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProxyAcquireParams {
    /// The Session ID receiving the proxy.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: String,
    /// The target domain, when known before opening the Session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub domain: Option<String>,
    /// The proxy server URL being replaced on escalation, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub replacing: Option<String>,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Proxy provider Plugin or SDK handler answers to `proxy.acquire`:
/// `{ server, username?, password? }`. Its `Debug` redacts `password`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProxyAcquireResult {
    /// The proxy server URL (`http://`, `socks5://`, or `socks5h://`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub server: String,
    /// Optional proxy username.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub username: Option<String>,
    /// Optional proxy password; held as a zeroizing secret by the engine and
    /// never logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub password: Option<String>,
}

impl fmt::Debug for ProxyAcquireResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyAcquireResult")
            .field("server", &self.server)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// What `proxy_handler_failed` details.
pub type ProxyHandlerFailedDetails = PluginHandlerFailedDetails;

/// A Proxy provider SDK handler that failed with an exception (ADR 0104).
pub const PROXY_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "proxy_handler_failed",
    description: "The Proxy provider SDK handler `proxy.provider` names raised an exception or answered `proxy.acquire` with an invalid shape. Fix the handler, or choose another Proxy provider.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Proxy provider Plugin kind.
pub const PROXY_PROVIDER_KIND: PluginKind = PluginKind {
    name: "proxy",
    description: "Supplies one proxy per Session when `proxy.provider` chooses it.",
    methods: &[PluginMethod {
        name: "acquire",
        description: "Acquires one proxy server and optional credentials for a Session.",
        params: schema_of::<ProxyAcquireParams>,
        result: schema_of::<ProxyAcquireResult>,
    }],
    chosen_by: Some(&PROXY_PROVIDER),
    sdk_option: Some("proxy_providers"),
    sdk_builder: Some("proxy_provider"),
    sdk_stream: None,
    handler_failed: Some(&PROXY_HANDLER_FAILED),
    unavailable: Some(&PROXY_PROVIDER_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// 6. Search provider (`search`, chosen by `search.provider`)
// ---------------------------------------------------------------------------

/// The Search provider's method, its wire name with its kind's.
pub const SEARCH_QUERY: &str = "search.query";

/// `search.provider` (ADRs 0033 and 0104).
pub const SEARCH_PROVIDER: Setting = Setting {
    name: "search.provider",
    description: "The Search provider answering web search queries: an installed Search provider Plugin or an SDK handler registered on `connect()`. None by default.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::NotByRecipeOrModel,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `search.query` sends a Search provider Plugin or SDK handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchQueryParams {
    /// The search query text.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub query: String,
    /// Optional maximum number of hits requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: Option<u32>,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// One search hit returned by a Search provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchHit {
    /// The hit's URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Optional title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub title: Option<String>,
    /// Optional snippet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub snippet: Option<String>,
}

/// What a Search provider Plugin or SDK handler answers to `search.query`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchQueryResult {
    /// The ordered search hits.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub results: Vec<SearchHit>,
}

/// What `search_handler_failed` details.
pub type SearchHandlerFailedDetails = PluginHandlerFailedDetails;

/// What `search_provider_unavailable` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchProviderUnavailableDetails {
    /// The Search provider's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub provider: String,
}

/// A Search provider SDK handler that failed with an exception (ADR 0104).
pub const SEARCH_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "search_handler_failed",
    description: "The Search provider SDK handler `search.provider` names raised an exception or answered `search.query` with an invalid shape. Fix the handler.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Search provider that no one answers for (ADR 0104).
pub const SEARCH_PROVIDER_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "search_provider_unavailable",
    description: "No one answers for the Search provider `search.provider` names: its Plugin cannot start, or its SDK handler left the call unanswered.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Search provider Plugin kind.
pub const SEARCH_PROVIDER_KIND: PluginKind = PluginKind {
    name: "search",
    description: "Answers search queries when `search.provider` chooses it.",
    methods: &[PluginMethod {
        name: "query",
        description: "Runs one search query and returns its ranked hits.",
        params: schema_of::<SearchQueryParams>,
        result: schema_of::<SearchQueryResult>,
    }],
    chosen_by: Some(&SEARCH_PROVIDER),
    sdk_option: Some("search_providers"),
    sdk_builder: Some("search_provider"),
    sdk_stream: None,
    handler_failed: Some(&SEARCH_HANDLER_FAILED),
    unavailable: Some(&SEARCH_PROVIDER_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

// ---------------------------------------------------------------------------
// 7. Code source (`code`, chosen by `secrets.<name>.code_source`)
// ---------------------------------------------------------------------------

/// The Code source's method, its wire name with its kind's.
pub const CODE_READ: &str = "code.read";

/// What `code.read` sends a Code source Plugin or SDK handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CodeReadParams {
    /// The code source name from `secrets.placeholders.<name>.code_source`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source: String,
    /// Optional domain requesting the one-time code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub domain: Option<String>,
    /// Optional extra filter metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub metadata: BTreeMap<String, String>,
    /// The registered SDK handler's name; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Code source Plugin or SDK handler answers to `code.read`.
/// Its `Debug` redacts `code`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeReadResult {
    /// The one-time code value; held as a zeroizing secret by the engine.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
}

impl fmt::Debug for CodeReadResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodeReadResult")
            .field("code", &"[REDACTED]")
            .finish()
    }
}

/// What `code_handler_failed` details.
pub type CodeHandlerFailedDetails = PluginHandlerFailedDetails;

/// What `code_source_unavailable` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CodeSourceUnavailableDetails {
    /// The Code source's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source: String,
}

/// A Code source SDK handler that failed with an exception (ADR 0104).
pub const CODE_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "code_handler_failed",
    description: "The Code source SDK handler raised an exception or answered `code.read` with an invalid shape. Fix the handler.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Code source that no one answers for (ADR 0104).
pub const CODE_SOURCE_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "code_source_unavailable",
    description: "No one answers for the named Code source: its Plugin cannot start, or its SDK handler left the call unanswered.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Code source Plugin kind.
pub const CODE_SOURCE_KIND: PluginKind = PluginKind {
    name: "code",
    description: "Reads a one-time login code when `secrets.placeholders.<name>.code_source` names it.",
    methods: &[PluginMethod {
        name: "read",
        description: "Reads one pending one-time login code.",
        params: schema_of::<CodeReadParams>,
        result: schema_of::<CodeReadResult>,
    }],
    chosen_by: None,
    sdk_option: Some("code_sources"),
    sdk_builder: Some("code_source"),
    sdk_stream: None,
    handler_failed: Some(&CODE_HANDLER_FAILED),
    unavailable: Some(&CODE_SOURCE_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

/// All seven additional Collie Plugin kinds, their choosing settings, and
/// their Error codes.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[
        BROWSER_HANDLER_FAILED,
        BROWSER_BACKEND_UNAVAILABLE,
        MODEL_HANDLER_FAILED,
        DECISION_HANDLER_FAILED,
        DECISION_PROVIDER_UNAVAILABLE,
        CHALLENGE_HANDLER_FAILED,
        CHALLENGE_SOLVER_UNAVAILABLE,
        PROXY_HANDLER_FAILED,
        SEARCH_HANDLER_FAILED,
        SEARCH_PROVIDER_UNAVAILABLE,
        CODE_HANDLER_FAILED,
        CODE_SOURCE_UNAVAILABLE,
    ],
    plugin_kinds: &[
        BROWSER_BACKEND_KIND,
        MODEL_PROVIDER_KIND,
        DECISION_PROVIDER_KIND,
        CHALLENGE_SOLVER_KIND,
        PROXY_PROVIDER_KIND,
        SEARCH_PROVIDER_KIND,
        CODE_SOURCE_KIND,
    ],
    metrics: &[],
    settings: &[BROWSER_BACKEND, CHALLENGE_SOLVER, SEARCH_PROVIDER],
    hook_stages: &[],
    shared_type_values: &[],
};
