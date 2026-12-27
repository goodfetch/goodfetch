//! Shared standalone CLI helpers for Foxhound's top-level commands (`read`,
//! `map`, `batch`).

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Args as _, Command, FromArgMatches as _};
use goodfetch_collie::executable::catalog_commands::StandaloneCall;
use goodfetch_collie::executable::engine_choice::{Choice, EngineChoice, EngineFlags};
use goodfetch_collie::executable::output::{ColourFlag, Human};
use goodfetch_collie::executable::{Machine, SettingsFlags};
use goodfetch_engine::{Dependencies, Engine};
use serde_json::{Map, Value};

pub(super) const JSON: &str = "json";

/// Adds `--set`, `--settings`, `--json`, engine flags, and colour flags to a
/// standalone Foxhound command.
pub(super) fn add_standalone_flags(command: Command, json_help: &'static str) -> Command {
    let about = command.get_about().cloned();
    let long_about = command.get_long_about().cloned();
    let command = SettingsFlags::augment_args(command).arg(
        Arg::new(JSON)
            .long(JSON)
            .action(ArgAction::SetTrue)
            .help(json_help),
    );
    let command = EngineFlags::augment_args(command);
    let mut command = ColourFlag::augment_args(command);
    if let Some(about) = about {
        command = command.about(about);
    }
    if let Some(long_about) = long_about {
        command = command.long_about(long_about);
    }
    command
}

/// Inserts merged `--settings` and `--set` entries into `params["settings"]`
/// when non-empty.
pub(super) fn fill_settings(matches: &ArgMatches, params: &mut Map<String, Value>) {
    if let Ok(flags) = SettingsFlags::from_arg_matches(matches) {
        let settings = flags.run_layer();
        if !settings.is_empty() {
            params.insert("settings".to_owned(), Value::Object(settings));
        }
    }
}

/// Constructs a boxed [`StandaloneCall`] from parsed `matches`, `params`, and
/// an executor function.
pub(super) fn make_standalone_call(
    matches: &ArgMatches,
    params: Map<String, Value>,
    run: fn(&Engine, Dependencies, &EngineChoice<'_>, Value, bool, &Human) -> ExitCode,
) -> Box<dyn StandaloneCall> {
    let engine_flags = EngineFlags::from_arg_matches(matches).unwrap_or_default();
    Box::new(StandaloneOperationCall {
        params: Value::Object(params),
        json: matches.get_flag(JSON),
        choice: engine_flags.choice(),
        run,
    })
}

struct StandaloneOperationCall {
    params: Value,
    json: bool,
    choice: Choice,
    run: fn(&Engine, Dependencies, &EngineChoice<'_>, Value, bool, &Human) -> ExitCode,
}

impl StandaloneCall for StandaloneOperationCall {
    fn run(
        self: Box<Self>,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        let warn = |text: &str| human.warning(text);
        let reach = EngineChoice::passing(self.choice, machine, &warn);
        (self.run)(engine, dependencies, &reach, self.params, self.json, human)
    }
}
