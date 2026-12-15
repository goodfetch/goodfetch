//! `run erase <run> [--value <v>] [--key <k>]` (ADR 0016; spec #565,
//! story 4-120): erasing personal data across a Run's stored Records, Baseline
//! rows, Checkpoint fields and Response cache entries is a person's answer, so
//! the CLI offers it as an interactive prompt only, written by hand since the
//! catalog keeps `run.erase` off every generated surface. Under `--json`, or
//! when stdin is no terminal, as under a pipe, a script, an agent or CI, it is
//! refused with `person_required` before any engine call, and exits `4`.

use goodfetch_collie::executable::catalog_commands::{Call, OwnCommand};
use goodfetch_protocol::foxhound::erase::RUN_ERASE;

use super::erase::Erase;

/// `run erase`, the only command of `run.erase`.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: RUN_ERASE.name,
    replaces: &[],
    about: Some(
        "Erases matching Records, Baseline rows, Checkpoint fields and Response cache entries of a run no engine runs, once you answer yes",
    ),
    args: |command, _| command,
    read: |_, _| {
        Box::new(Erase {
            elsewhere: Some("erase it in the Kennel"),
            question,
            warning: WARNING,
            declined: "Nothing was erased from the run.",
        })
    },
};

/// What the person is warned of before the question.
const WARNING: &str = "Erasing deletes every matching Record, Baseline row, Checkpoint field, kept Export and Response cache entry of the run, and cannot be undone.";

/// The question the prompt asks: which run.
fn question(call: &Call) -> String {
    let run_id = call.param_str("run_id").unwrap_or_default();
    format!("Erase matching data from the run `{run_id}`?")
}
