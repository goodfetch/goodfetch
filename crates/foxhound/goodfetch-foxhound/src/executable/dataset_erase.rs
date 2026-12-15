//! `dataset erase --run-id <run> --dataset <dataset>` (ADR 0031; spec
//! #1937, story 214): erasing a Dataset is a person's answer, so the CLI
//! offers it as a prompt only, written by hand since the catalog keeps
//! `dataset.erase` off every generated surface. Its flags are those the
//! catalog gives its params, as for the `dataset` group's other commands.
//! It asks once at the terminal, after a warning that the erase cannot be
//! undone, and calls `dataset.erase` only when the person answers yes;
//! under `--json`, or when stdin is no terminal, as under a pipe, a script,
//! an agent or CI, it is refused with `person_required` before any engine
//! call, and exits `4`. It erases on the engine its command line chooses,
//! which refuses a run it runs.

use goodfetch_collie::executable::catalog_commands::{Call, OwnCommand};
use goodfetch_protocol::foxhound::erase::DATASET_ERASE;

use super::erase::Erase;

/// `dataset erase`, the only command of `dataset.erase`.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: DATASET_ERASE.name,
    replaces: &[],
    about: Some("Erases every Record of a Dataset of a run no engine runs, once you answer yes"),
    args: |command, _| command,
    read: |_, _| {
        Box::new(Erase {
            elsewhere: None,
            question,
            warning: WARNING,
            declined: "The Dataset was not erased.",
        })
    },
};

/// What the person is warned of before the question.
const WARNING: &str = "Erasing deletes every committed and rejected Record of the Dataset from the run, and every Export kept of the run, and cannot be undone.";

/// The question the prompt asks: which Dataset of which run.
fn question(call: &Call) -> String {
    let named = |name: &str| call.param_str(name).unwrap_or_default();
    format!(
        "Erase the Dataset `{}` of the run `{}`?",
        named("dataset"),
        named("run_id")
    )
}
