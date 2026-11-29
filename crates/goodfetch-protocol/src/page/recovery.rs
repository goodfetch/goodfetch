//! Lost-login recovery ladder types and the program's scripted `login`
//! handler (`session.on_login` and `session.login`; ADRs 0006, 0081 and 0092;
//! ticket #747).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, PageId, SessionId};
use crate::catalog::{
    HandlerRequest, Operation, OperationClass, OperationKind, Reach, Stability, schema_of,
};
use crate::jsonrpc::RequestId;

/// One step of the lost-login recovery ladder (ADRs 0006 and 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStep {
    /// Declared `session.recovery.refresh` request through `page.request`.
    Refresh,
    /// Re-import from the Session's source.
    Reimport,
    /// The program's scripted `login` function.
    Login,
    /// The built-in Agent's login step.
    Agent,
    /// A Human pause waiting for a person to log in.
    HumanPause,
}

impl RecoveryStep {
    /// Its `snake_case` name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Reimport => "reimport",
            Self::Login => "login",
            Self::Agent => "agent",
            Self::HumanPause => "human_pause",
        }
    }
}

/// How one step of the lost-login recovery ladder ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStepOutcome {
    /// The step did not run (unconfigured, disabled by setting, or cap reached).
    Skipped,
    /// The step ran and did not restore the login.
    Failed,
    /// The step restored the login and passed the Page check.
    Recovered,
}

/// One step recorded in `logged_out`'s details (ADRs 0006 and 0092).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryStepRecord {
    /// Which step of the ladder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub step: RecoveryStep,
    /// How it ended.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: RecoveryStepOutcome,
    /// Why it was skipped or did not recover.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
}

/// What `session.on_login` takes: the Session whose lost logins the program's
/// `login` function recovers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionOnLoginParams {
    /// The Session.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
}

/// What `session.on_login` answers when its Session closes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionLoginEnded {}

/// What `session.login` sends to the Client's registered `login` handler when
/// a page of its Session meets a login page (ADR 0092).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionLoginHandleParams {
    /// The id of the `session.on_login` call whose handler is invoked.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: RequestId,
    /// The Session whose login expired.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub session_id: SessionId,
    /// The page whose call met the login page; its turn is yielded while the
    /// handler runs so its Gestures run freely.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The URL of the login page that triggered recovery.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The HTTP status of the login page response.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: u16,
}

/// What the Client replies to `session.login` once its `login` function ends;
/// an error reply chains the exception onto `logged_out` if later steps do
/// not recover, or records it in the Run trace and Provenance if they do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionLoginHandled {}

/// `session.on_login`.
pub const SESSION_ON_LOGIN: Operation = Operation {
    name: "session.on_login",
    description: "Registers the program's scripted `login` function on a Session for the lost-login recovery ladder (ADRs 0006, 0081 and 0092). Stays open until cancelled or the Session closes; when a page meets a login page, the engine sends `session.login` to this Client while yielding the page's turn.",
    class: OperationClass::Effect,
    kind: OperationKind::Sequence,
    reach: Reach::SdkOnly,
    params: schema_of::<SessionOnLoginParams>,
    result: schema_of::<SessionLoginEnded>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `session.login`: the engine asking the Client's scripted `login` handler
/// to recover a lost login on a page.
pub const SESSION_LOGIN_HANDLE: HandlerRequest = HandlerRequest {
    name: "session.login",
    description: "Asks the Client's scripted `login` function registered via `session.on_login` to log back in on the page whose navigation met a login page (ADRs 0006 and 0092).",
    params: schema_of::<SessionLoginHandleParams>,
    result: schema_of::<SessionLoginHandled>,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};
