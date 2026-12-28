//! `session live <session> --origin <origin>` (ADRs 0031 and 0149; issue 1014):
//! issues a short-lived, single-use Live view grant for an open Session on the
//! running Daemon so a person with only the CLI and a headless browser can open
//! the documented sample page themselves. The CLI serves nothing.
//!
//! Because a Live view grant lets its holder watch or act in a Session, the
//! command runs interactively at a terminal only: under `--json`, or when stdin
//! is no terminal (a pipe, a script, an agent or CI), it is refused with
//! `person_required` before any engine call ([`prompts`]).
//!
//! [`prompts`]: super::prompts

use std::process::ExitCode;
use std::time::Duration;

use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::live_view::{
    LiveViewGrantMode, SESSION_GRANT_LIVE_VIEW, SessionGrantLiveViewParams,
};
use goodfetch_protocol::page::SessionId;

use super::daemon::Machine;
use super::engine_choice::{Choice, EngineChoice};
use super::exit_codes;
use super::operation::run_operation;
use super::output::{self, Human};
use super::prompts::Prompt;

/// Default grant TTL for `session live`: 15 minutes (within
/// `live_view.grant.max_ttl`'s 1-hour ceiling).
pub(super) const DEFAULT_TTL_MS: u64 = 15 * 60 * 1000;

const LIVE: Prompt = Prompt {
    operation: &SESSION_GRANT_LIVE_VIEW,
    elsewhere: None,
};

/// Parsed mode flag for `session live`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum ModeArg {
    /// Watch frames only; the engine drops all input.
    View,
    /// Watch and take control of the Session.
    Control,
}

impl From<ModeArg> for LiveViewGrantMode {
    fn from(mode: ModeArg) -> Self {
        match mode {
            ModeArg::View => Self::View,
            ModeArg::Control => Self::Control,
        }
    }
}

/// Asks the person at a terminal to confirm issuing a Live view grant for
/// `session_id` and prints the resulting grant and sample-page instructions.
/// Refused with `person_required` under `--json`, in a pipe, or from a script.
#[expect(
    clippy::too_many_arguments,
    reason = "matches executable.rs command dispatch parameters"
)]
pub(super) fn live(
    engine: &Engine,
    dependencies: Dependencies,
    (machine, choice): (&Machine<'_>, Choice),
    session_id: String,
    origins: Vec<String>,
    mode: ModeArg,
    ttl_ms: u64,
    json: bool,
    human: &Human,
) -> ExitCode {
    let mode_label = match mode {
        ModeArg::View => "view-only",
        ModeArg::Control => "control",
    };
    let origin_summary = if origins.is_empty() {
        "no Origin header".to_owned()
    } else {
        origins.join(", ")
    };
    let question = format!(
        "Issue a {mode_label} Live view grant for Session `{session_id}` (ttl {ttl_ms} ms, origins: {origin_summary})?"
    );
    let warning = (mode == ModeArg::Control).then_some(
        "A control grant lets its holder interact with this Session's pages until it expires or is revoked.",
    );
    let asked = LIVE
        .person_present_for("session live", json, human)
        .and_then(|()| LIVE.ask_for("session live", &question, warning, human));
    match asked {
        Ok(true) => {}
        Ok(false) => {
            output::line("No Live view grant was issued.");
            return ExitCode::from(exit_codes::SUCCESS);
        }
        Err(exit) => return exit,
    }

    let params = SessionGrantLiveViewParams {
        session_id: SessionId(session_id),
        mode: mode.into(),
        ttl: Duration::from_millis(ttl_ms),
        origins,
    };
    let warn = |text: &str| human.warning(text);
    let reach = EngineChoice::passing(choice, machine, &warn);
    let params = serde_json::to_value(&params).expect("invariant: the params serialize");
    match run_operation(
        engine,
        dependencies,
        &reach,
        &SESSION_GRANT_LIVE_VIEW,
        params,
        false,
        human,
    ) {
        Ok(result) => {
            output::fields(&result, human);
            output::line(
                "Serve the documented sample page yourself (docs/live-view.md) and paste `url`, `token`, and the Session ID; the CLI serves nothing.",
            );
            ExitCode::from(exit_codes::SUCCESS)
        }
        Err(exit) => exit,
    }
}
